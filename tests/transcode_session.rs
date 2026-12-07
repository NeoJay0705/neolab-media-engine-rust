//! RT: `node:test/transcode-session.test.ts` (P9c T8a, D16: the FFmpeg session's I/O and failure detection, against the fake
//! ffmpeg `node:test/helpers/fake-ffmpeg.mjs` that misbehaves on purpose). 12 cases, same names and expected values. The fake
//! is run from the Node repository (`$NODE_ENGINE_DIR`, its shebang `#!/usr/bin/env node`) and driven by `FAKE_FFMPEG` through
//! `SessionOptions.env`.
//!
//! RO (M3 addendum §4, class (d); PD2, PD3): in the same rig, the stdio of the child as seen from `/proc`, and the leak checks
//! after `done`, after `failed`, after `close()` and after a spawn error (no zombie, the parent's open descriptors back to
//! their value, no engine timer left), plus a session with 10 outputs (the descriptor placement case).
//!
//! The RO cases read process-wide state (the descriptors and the children of this test process), so every case of this file
//! takes one lock and the cases run one after the other.

// The serial lock is held across awaits on purpose: every case runs on its own thread and runtime, and the lock only keeps the
// cases of this file one after the other (they count the descriptors of the whole process).
#![allow(clippy::await_holding_lock)]

mod helpers;

use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::harness::{date_now, run, sleep, wait_for, wait_until};
use helpers::node::node_dir;
use neolab_media_engine::evloop;
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::avc::{VideoCodec, VideoConfig, parse_avcc};
use neolab_media_engine::transcode::flvreader::{
    FlvReaderKind, OutputAudioFrame, OutputVideoFrame,
};
use neolab_media_engine::transcode::mkv::{MkvAudioCodec, MkvAudioTrack, MkvTrack, MkvVideoTrack};
use neolab_media_engine::transcode::session::{
    FfmpegSession, SessionFailure, SessionFailureKind, SessionHandlers, SessionOptions,
    SessionOutputSpec,
};
use serde_json::{Value, json};

static SERIAL: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

const AVCC_HEX: &str = "0142c00affe100166742c00ada109b0110000003001000000303c0f1226a01000468ce0fc8";

fn fake_path() -> String {
    format!("{}/test/helpers/fake-ffmpeg.mjs", node_dir())
}

// ---------------------------------------------------------------- rig

#[derive(Default)]
struct RigState {
    configs: RefCell<Vec<(usize, VideoConfig)>>,
    frames: RefCell<Vec<(usize, OutputVideoFrame)>>,
    eofs: RefCell<Vec<usize>>,
    calls: RefCell<Vec<&'static str>>,
    failure: RefCell<Option<SessionFailure>>,
    tail: RefCell<Vec<String>>,
    done: RefCell<bool>,
}

struct Handlers(Rc<RigState>);

impl SessionHandlers for Handlers {
    fn config(&self, i: usize, config: &VideoConfig) {
        self.0.configs.borrow_mut().push((i, config.clone()));
    }
    fn video(&self, i: usize, frame: OutputVideoFrame) {
        self.0.frames.borrow_mut().push((i, frame));
    }
    fn eof(&self, i: usize) {
        self.0.eofs.borrow_mut().push(i);
    }
    fn failed(&self, failure: SessionFailure, stderr_tail: Vec<String>) {
        self.0.calls.borrow_mut().push("failed");
        *self.0.failure.borrow_mut() = Some(failure);
        *self.0.tail.borrow_mut() = stderr_tail;
    }
    fn done(&self) {
        self.0.calls.borrow_mut().push("done");
        *self.0.done.borrow_mut() = true;
    }
}

struct Rig {
    session: FfmpegSession,
    s: Rc<RigState>,
}

impl Rig {
    fn failure(&self) -> Option<SessionFailure> {
        self.s.failure.borrow().clone()
    }
    fn tail(&self) -> Vec<String> {
        self.s.tail.borrow().clone()
    }
    fn done(&self) -> bool {
        *self.s.done.borrow()
    }
    fn calls(&self) -> Vec<&'static str> {
        self.s.calls.borrow().clone()
    }
    fn configs_len(&self) -> usize {
        self.s.configs.borrow().len()
    }
    fn frames_len(&self) -> usize {
        self.s.frames.borrow().len()
    }
    fn pid(&self) -> u32 {
        self.session.pid().expect("a running process")
    }
}

thread_local! {
    /// `const sessions: FfmpegSession[]` of the Node test.
    static SESSIONS: RefCell<Vec<FfmpegSession>> = const { RefCell::new(Vec::new()) };
}

/// `afterEach`: closes every session; here also after the children are gone (a runtime must not end with a running child). If a
/// case panics the children it started are killed.
struct Cleanup;

impl Drop for Cleanup {
    fn drop(&mut self) {
        for s in SESSIONS.with(|s| std::mem::take(&mut *s.borrow_mut())) {
            if let Some(pid) = s.pid() {
                if is_our_child(pid) {
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
        }
    }
}

async fn after_each() {
    let all = SESSIONS.with(|s| std::mem::take(&mut *s.borrow_mut()));
    for s in &all {
        s.close();
    }
    for s in &all {
        if let Some(pid) = s.pid() {
            wait_until(|| !alive(pid), 10_000, "the session's process ends").await;
        }
    }
}

fn default_env(fake: &Value) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("FAKE_FFMPEG".into(), fake.to_string()));
    env
}

fn base_options(fake: &Value, outputs: usize) -> SessionOptions {
    SessionOptions {
        ffmpeg_path: fake_path(),
        args: ["-f".to_string(), "flv".to_string()]
            .into_iter()
            .chain((0..outputs).map(|i| format!("pipe:{}", 3 + i)))
            .collect(),
        tracks: vec![MkvTrack::Video(MkvVideoTrack {
            number: 1,
            codec: VideoCodec::Avc1,
            codec_private: parse_avcc(&hex(AVCC_HEX)).unwrap().raw,
            width: 64,
            height: 64,
            default_duration_ns: 33_333_333.0,
        })],
        video_track: Some(1),
        audio_track: None,
        base_ticks: 90.0 * 1000.0,
        outputs: (0..outputs)
            .map(|i| SessionOutputSpec {
                kind: FlvReaderKind::Video,
                fd: 3 + i as u32,
            })
            .collect(),
        max_input_buffer_ms: 2000,
        stall_timeout_ms: 600,
        logger: create_logger(Some(Rc::new(|_: &str| {})), None, None),
        end_grace_ms: None,
        kill_grace_ms: None,
        env: Some(default_env(fake)),
        mono: None,
    }
}

/// `start(fake, o, outputs)`.
fn start(fake: Value, tweak: impl FnOnce(&mut SessionOptions), outputs: usize) -> Rig {
    let mut o = base_options(&fake, outputs);
    tweak(&mut o);
    start_with(o)
}

fn start_with(o: SessionOptions) -> Rig {
    let s = Rc::new(RigState::default());
    let session = FfmpegSession::new(o, Rc::new(Handlers(Rc::clone(&s)))).expect("a session");
    SESSIONS.with(|v| v.borrow_mut().push(session.clone()));
    Rig { session, s }
}

fn frame(i: u64, size: usize) -> OutputVideoFrame {
    OutputVideoFrame {
        dts: ((1000 + i * 40) * 90) as f64,
        cts: 0.0,
        keyframe: i % 25 == 0,
        data: Bytes::from(vec![1u8; size]),
    }
}

/// `process.kill(pid, 0)`.
fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn is_our_child(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let after = s.rsplit_once(')')?.1.to_string();
            after.split_whitespace().nth(1)?.parse::<u32>().ok()
        })
        .is_some_and(|ppid| ppid == std::process::id())
}

// ---------------------------------------------------------------- RT: session I/O

/// node:test/transcode-session.test.ts:79 — "reads every output: a configuration, frames with the session base added back,
/// EOF; end() closes stdin and the process exits 0 -> done"
#[tokio::test]
async fn reads_every_output_a_configuration_frames_with_the_session_base_added_back_eof_end_closes_stdin_and_the_process_exits_0_done()
 {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "ok", "intervalMs": 10 }), |_| {}, 2);
        for i in 0..5 {
            r.session.write_video(frame(i, 10)).unwrap();
        }
        wait_until(|| r.frames_len() >= 10, 5000, "frames on both outputs").await;
        r.session.end();
        wait_until(|| r.done(), 5000, "done").await;
        assert_eq!(r.calls(), vec!["done"]);
        let mut cfg: Vec<usize> = r.s.configs.borrow().iter().map(|(i, _)| *i).collect();
        cfg.sort();
        assert_eq!(cfg, vec![0, 1]);
        assert_eq!(r.s.configs.borrow()[0].1.width, 64);
        let mut eofs = r.s.eofs.borrow().clone();
        eofs.sort();
        assert_eq!(eofs, vec![0, 1]);
        for out in [0usize, 1] {
            let f: Vec<OutputVideoFrame> =
                r.s.frames
                    .borrow()
                    .iter()
                    .filter(|(i, _)| *i == out)
                    .map(|(_, x)| x.clone())
                    .collect();
            assert_eq!(f[0].dts, (1000 * 90) as f64); // FLV ts 0 + base 1000 ms
            assert_eq!(f[1].dts, (1010 * 90) as f64);
            assert!(f[0].keyframe);
            assert!(!f[1].keyframe);
        }
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:98 — "an input that is not fed is not a stall: no frames for longer than
/// stallTimeoutMs while nothing is written"
#[tokio::test]
async fn an_input_that_is_not_fed_is_not_a_stall_no_frames_for_longer_than_stall_timeout_ms_while_nothing_is_written()
 {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "silent" }), |_| {}, 2);
        r.session.write_video(frame(0, 10)).unwrap();
        sleep(150).await;
        // the input stays idle: after one second the outputs were silent for more than 600 ms, but nothing was fed
        sleep(1300).await;
        assert_eq!(r.failure(), None);
        assert_eq!(r.calls(), Vec::<&str>::new());
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:108 — "close(): no callbacks; stdin end + SIGTERM, then SIGKILL after the grace when
/// the process ignores SIGTERM"
#[tokio::test]
async fn close_no_callbacks_stdin_end_sigterm_then_sigkill_after_the_grace_when_the_process_ignores_sigterm()
 {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(
            json!({ "mode": "hang", "ignoreTerm": true }),
            |o| o.kill_grace_ms = Some(300),
            2,
        );
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        let pid = r.pid();
        r.session.close();
        sleep(150).await;
        assert!(alive(pid)); // SIGTERM ignored, SIGKILL not yet
        wait_until(|| !alive(pid), 3000, "SIGKILL").await;
        assert_eq!(r.calls(), Vec::<&str>::new());
        after_each().await;
    })
    .await;
}

// ---------------------------------------------------------------- RT: session failures (D16)

/// node:test/transcode-session.test.ts:122 — "process exit: the cause, the exit status and the last 20 stderr lines (the
/// earlier lines are not kept)"
#[tokio::test]
async fn process_exit_the_cause_the_exit_status_and_the_last_20_stderr_lines_the_earlier_lines_are_not_kept()
 {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "exit", "lines": 30, "code": 3 }), |_| {}, 2);
        wait_for(|| r.failure(), 5000, "failure").await;
        let f = r.failure().unwrap();
        assert_eq!(f.kind, SessionFailureKind::Exit);
        assert!(f.detail.contains("exit status 3"), "{}", f.detail);
        assert_eq!(r.tail().len(), 20);
        assert_eq!(r.tail()[0], "fake ffmpeg line 10");
        assert_eq!(r.tail()[19], "fake ffmpeg line 29");
        assert_eq!(r.calls(), vec!["failed"]);
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:133 — "a process that cannot be started: spawn_error"
#[tokio::test]
async fn a_process_that_cannot_be_started_spawn_error() {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(
            json!({}),
            |o| o.ffmpeg_path = "/nonexistent/ffmpeg".into(),
            2,
        );
        wait_for(|| r.failure(), 5000, "failure").await;
        let f = r.failure().unwrap();
        assert_eq!(f.kind, SessionFailureKind::SpawnError);
        assert!(f.detail.contains("ENOENT"), "{}", f.detail);
        assert_eq!(f.detail, "spawn /nonexistent/ffmpeg ENOENT"); // PD5
        assert_eq!(r.calls(), vec!["failed"]);
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:141 — "an output that is not an FLV: flv_parse on that output; the process is killed"
#[tokio::test]
async fn an_output_that_is_not_an_flv_flv_parse_on_that_output_the_process_is_killed() {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "badflv" }), |_| {}, 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_for(|| r.failure(), 5000, "failure").await;
        let f = r.failure().unwrap();
        assert_eq!(f.kind, SessionFailureKind::FlvParse);
        assert_eq!(f.output, Some(0));
        assert_eq!(r.calls(), vec!["failed"]);
        let pid = r.pid();
        wait_until(|| !alive(pid), 3000, "process killed").await;
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:150 — "one output stalls while the input is fed: stall on that output (the others
/// keep running)"
#[tokio::test]
async fn one_output_stalls_while_the_input_is_fed_stall_on_that_output_the_others_keep_running() {
    let _l = lock();
    run(20_000, async {
        let _c = Cleanup;
        let r = start(
            json!({ "mode": "stall", "fd": 4, "intervalMs": 20 }),
            |o| o.stall_timeout_ms = 600,
            2,
        );
        let t0 = date_now();
        let mut i = 0;
        while r.failure().is_none() && date_now() - t0 < 8000 {
            r.session.write_video(frame(i, 10)).unwrap();
            sleep(40).await;
            i += 1;
        }
        let f = r.failure().expect("a failure");
        assert_eq!(f.kind, SessionFailureKind::Stall);
        assert_eq!(f.output, Some(1));
        assert!(date_now() - t0 >= 600);
        assert!(r.s.frames.borrow().iter().any(|(i, _)| *i == 0));
        let pid = r.pid();
        wait_until(|| !alive(pid), 3000, "process killed").await;
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:163 — "an encoder that goes silent on every output while the input is fed: stall"
#[tokio::test]
async fn an_encoder_that_goes_silent_on_every_output_while_the_input_is_fed_stall() {
    let _l = lock();
    run(20_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "silent" }), |o| o.stall_timeout_ms = 500, 2);
        let t0 = date_now();
        let mut i = 0;
        while r.failure().is_none() && date_now() - t0 < 8000 {
            r.session.write_video(frame(i, 10)).unwrap();
            sleep(40).await;
            i += 1;
        }
        assert_eq!(
            r.failure().expect("a failure").kind,
            SessionFailureKind::Stall
        );
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:173 — "stdin backlog over maxInputBufferMs of media (FFmpeg does not read):
/// input_backlog"
#[tokio::test]
async fn stdin_backlog_over_max_input_buffer_ms_of_media_ffmpeg_does_not_read_input_backlog() {
    let _l = lock();
    run(20_000, async {
        let _c = Cleanup;
        let r = start(
            json!({ "mode": "noread", "intervalMs": 20 }),
            |o| {
                o.max_input_buffer_ms = 400;
                o.stall_timeout_ms = 60_000;
            },
            2,
        );
        let mut i = 0u64;
        while i < 200 && r.failure().is_none() {
            r.session.write_video(frame(i, 100_000)).unwrap();
            sleep(5).await;
            i += 1;
        }
        let f = r.failure().expect("a failure");
        assert_eq!(f.kind, SessionFailureKind::InputBacklog);
        let digits = f.detail.chars().take_while(char::is_ascii_digit).count();
        assert!(
            digits > 0 && f.detail[digits..].starts_with(" ms of media"),
            "{}",
            f.detail
        );
        println!("input_backlog after {i} frames: {}", f.detail);
        assert!(i < 60, "{i}"); // 400 ms of media = 10 frames at 40 ms, plus the pipe's own buffer
        let pid = r.pid();
        wait_until(|| !alive(pid), 3000, "process killed").await;
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:186 — "after end(): a non-zero exit status is a failure"
#[tokio::test]
async fn after_end_a_non_zero_exit_status_is_a_failure() {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "ok", "exitCode": 5 }), |_| {}, 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        r.session.end();
        wait_for(|| r.failure(), 5000, "failure").await;
        let d = r.failure().unwrap().detail;
        assert!(d.contains("exit status 5"), "{d}");
        assert_eq!(r.calls(), vec!["failed"]);
        println!("detail after end(): {d:?}");
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:196 — "after end(): an output cut in the middle of a tag is a failure (an unfinished
/// segment must not look complete)"
#[tokio::test]
async fn after_end_an_output_cut_in_the_middle_of_a_tag_is_a_failure_an_unfinished_segment_must_not_look_complete()
 {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "truncate" }), |_| {}, 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        r.session.end();
        wait_for(|| r.failure(), 5000, "failure").await;
        let d = r.failure().unwrap().detail;
        assert!(d.contains("cut off"), "{d}");
        println!("detail after a cut-off output: {d:?}");
        after_each().await;
    })
    .await;
}

/// node:test/transcode-session.test.ts:205 — "a process that does not exit after end(): failure after the grace, the process
/// is killed"
#[tokio::test]
async fn a_process_that_does_not_exit_after_end_failure_after_the_grace_the_process_is_killed() {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(json!({ "mode": "hang" }), |o| o.end_grace_ms = Some(300), 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        r.session.end();
        wait_for(|| r.failure(), 5000, "failure").await;
        let d = r.failure().unwrap().detail;
        assert!(d.contains("did not exit"), "{d}");
        let pid = r.pid();
        wait_until(|| !alive(pid), 3000, "process killed").await;
        after_each().await;
    })
    .await;
}

// ---------------------------------------------------------------- RO helpers

/// `/proc/<pid>/fd`: (fd number, link target), sorted; the directory handle of the listing itself is left out.
fn fds_of(pid: &str) -> Vec<(u32, String)> {
    let mut v: Vec<(u32, String)> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|e| {
            let e = e.ok()?;
            let n = e.file_name().to_str()?.parse::<u32>().ok()?;
            let t = fs::read_link(e.path()).ok()?.to_string_lossy().into_owned();
            if t.starts_with("/proc/") && t.ends_with("/fd") {
                return None; // the read_dir handle
            }
            Some((n, t))
        })
        .collect();
    v.sort();
    v
}

fn own_fd_count() -> usize {
    fds_of("self").len()
}

fn own_sockets() -> usize {
    fds_of("self")
        .iter()
        .filter(|(_, t)| t.starts_with("socket:"))
        .count()
}

fn fd_flags(pid: u32, fd: u32) -> u32 {
    let s = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")).unwrap();
    let l = s.lines().find(|l| l.starts_with("flags:")).unwrap();
    u32::from_str_radix(l.split_whitespace().nth(1).unwrap(), 8).unwrap()
}

/// `/proc/<pid>` is gone, or the process is not a zombie.
fn no_zombie(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(s) => {
            let state = s
                .rsplit_once(')')
                .and_then(|(_, r)| r.trim_start().chars().next());
            state != Some('Z')
        }
    }
}

/// A script `#!/bin/bash` + `body`, executable, in `CARGO_TARGET_TMPDIR`.
fn script(dir: &Path, name: &str, body: &str) -> String {
    fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/bash\n{body}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p.to_str().unwrap().to_string()
}

fn tmp_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("session-{name}-{}", std::process::id()))
}

/// Starts and closes one session with a trivial child and lets everything settle, so that the process-wide state of the
/// runtime (tokio's SIGCHLD handling) exists before a descriptor count is taken.
async fn warm_up() -> usize {
    let r = start(
        json!({}),
        |o| {
            o.ffmpeg_path = "sleep".into();
            o.args = vec!["30".into()];
            o.outputs = vec![];
            o.kill_grace_ms = Some(300);
        },
        0,
    );
    let pid = r.pid();
    r.session.close();
    wait_until(|| !alive(pid), 5000, "warm-up child ends").await;
    settle().await
}

/// Waits until the descriptor count stays the same for 150 ms and returns it.
async fn settle() -> usize {
    let mut last = own_fd_count();
    let mut stable = Instant::now();
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        sleep(30).await;
        let n = own_fd_count();
        if n != last {
            last = n;
            stable = Instant::now();
        } else if stable.elapsed() >= Duration::from_millis(150) {
            return n;
        }
        assert!(Instant::now() < end, "descriptors do not settle");
    }
}

/// The leak assertions after a session ended: no zombie, the parent's descriptors back to `baseline`, no engine timer.
async fn assert_released(what: &str, pid: u32, baseline: usize) {
    wait_until(|| !alive(pid), 10_000, "the process is reaped").await;
    assert!(no_zombie(pid), "{what}: zombie {pid}");
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "{what}: /proc/{pid} is still there (reaped by the session)"
    );
    wait_until(
        || own_fd_count() == baseline && evloop::active_timer_count() == 0,
        5000,
        &format!("{what}: descriptors back to the baseline and no engine timer"),
    )
    .await;
    let fds = own_fd_count();
    let timers = evloop::active_timer_count();
    let table = evloop::timer_table_len();
    println!(
        "{what}: pid {pid} reaped; open fds {fds} (baseline {baseline}); active timers {timers}; timer records {table}"
    );
    assert_eq!(fds, baseline, "{what}: open descriptors");
    assert_eq!(timers, 0, "{what}: active engine timers");
    assert_eq!(table, 0, "{what}: timer records");
}

/// PD2 as seen from `/proc/<pid>`: fds 0, 2, 3...(2+n) are sockets, fd 1 is `/dev/null`, the child ends are blocking, and no
/// other descriptor is open except those this process had before the session. Returns the table.
fn assert_child_fds(pid: u32, n_outputs: usize, inherited: &[(u32, String)]) -> Vec<(u32, String)> {
    let fds = fds_of(&pid.to_string());
    let mut sockets = vec![0u32, 2];
    sockets.extend((0..n_outputs as u32).map(|i| 3 + i));
    for fd in &sockets {
        let t = fds
            .iter()
            .find(|(n, _)| n == fd)
            .unwrap_or_else(|| panic!("fd {fd} is not open: {fds:?}"));
        assert!(
            t.1.starts_with("socket:["),
            "fd {fd} is not a socket: {fds:?}"
        );
        let flags = fd_flags(pid, *fd);
        assert_eq!(
            flags & 0o4000,
            0,
            "fd {fd}: the child end is blocking (flags {flags:o})"
        );
    }
    let one = fds.iter().find(|(n, _)| *n == 1).expect("fd 1");
    assert_eq!(one.1, "/dev/null");
    for e in &fds {
        if sockets.contains(&e.0) || e.0 == 1 {
            continue;
        }
        assert!(
            inherited.contains(e),
            "fd beyond the stdio the test process had at start: {e:?} in {fds:?}"
        );
    }
    fds
}

// ---------------------------------------------------------------- RO cases

/// PD2: stdin (0), stderr (2) and the outputs (3...) of the child are sockets with a blocking child end, fd 1 is `/dev/null`,
/// nothing else is open; the parent holds exactly one end per pipe (it closed its copies of the child ends after the spawn).
async fn child_stdio_case(n_outputs: usize, baseline: usize) {
    let before_all = fds_of("self");
    let inherited: Vec<(u32, String)> =
        before_all.iter().filter(|(n, _)| *n > 2).cloned().collect();
    let sockets_before = own_sockets();
    let r = start(
        json!({}),
        |o| {
            o.ffmpeg_path = "sleep".into();
            o.args = vec!["30".into()];
            o.kill_grace_ms = Some(300);
            o.stall_timeout_ms = 60_000;
        },
        n_outputs,
    );
    let pid = r.pid();
    let table = assert_child_fds(pid, n_outputs, &inherited);
    println!("child {pid} ({n_outputs} outputs) /proc/{pid}/fd: {table:?}");
    for fd in std::iter::once(0u32)
        .chain(std::iter::once(2))
        .chain((0..n_outputs as u32).map(|i| 3 + i))
    {
        println!(
            "  child fd {fd} flags (octal) {:o} (O_NONBLOCK is 4000)",
            fd_flags(pid, fd)
        );
    }
    // the parent: one socket per pipe, none of the child ends
    assert_eq!(
        own_sockets(),
        sockets_before + n_outputs + 2,
        "the parent holds one end per pipe"
    );
    // the parent ends are non-blocking
    let own = fds_of("self");
    let new_sockets: Vec<&(u32, String)> = own
        .iter()
        .filter(|e| e.1.starts_with("socket:") && !before_all.contains(e))
        .collect();
    assert_eq!(new_sockets.len(), n_outputs + 2);
    for (n, _) in &new_sockets {
        let flags = fs::read_to_string(format!("/proc/self/fdinfo/{n}")).unwrap();
        let f = flags.lines().find(|l| l.starts_with("flags:")).unwrap();
        let v = u32::from_str_radix(f.split_whitespace().nth(1).unwrap(), 8).unwrap();
        assert_ne!(v & 0o4000, 0, "parent end fd {n} is non-blocking");
    }
    r.session.close();
    assert_released(
        &format!("stdio case, {n_outputs} outputs, closed"),
        pid,
        baseline,
    )
    .await;
}

/// RO: the stdio of the child (2 outputs, as the RT cases).
#[tokio::test]
async fn ro_child_stdio_is_sockets_dev_null_blocking_and_nothing_else() {
    let _l = lock();
    run(30_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        child_stdio_case(2, baseline).await;
        after_each().await;
    })
    .await;
}

/// RO: the descriptor placement with 10 outputs (child fds 3...12; sources are moved above 12 first) and every output delivers
/// its own data: a child writes a different FLV on each of fds 3...12.
#[tokio::test]
async fn ro_ten_outputs_are_placed_on_fds_3_to_12_and_each_delivers_its_own_data() {
    let _l = lock();
    run(60_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        // 1. the table of a child that only sleeps
        child_stdio_case(10, baseline).await;
        after_each().await;
        // 2. the data: output i carries its own tag (timestamp i * 10 ms, NAL payload [0x65, 0x80 + i])
        let dir = tmp_dir("ten");
        fs::create_dir_all(&dir).unwrap();
        let avcc = parse_avcc(&hex(AVCC_HEX)).unwrap().raw;
        let tag = |ts: u32, body: &[u8]| -> Vec<u8> {
            let mut h = vec![9u8];
            h.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            h.extend_from_slice(&(ts & 0xff_ffff).to_be_bytes()[1..]);
            h.push((ts >> 24) as u8);
            h.extend_from_slice(&[0, 0, 0]);
            let mut t = h;
            t.extend_from_slice(body);
            t.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
            t
        };
        let mut body = String::new();
        for i in 0..10u32 {
            let mut flv = hex("464c56010100000009") ;
            flv.extend_from_slice(&[0, 0, 0, 0]);
            let mut cfg = vec![0x17, 0, 0, 0, 0];
            cfg.extend_from_slice(&avcc);
            flv.extend(tag(0, &cfg));
            flv.extend(tag(i * 10, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0x80 + i as u8]));
            fs::write(dir.join(format!("out-{i}.flv")), flv).unwrap();
            body.push_str(&format!("cat '{}/out-{i}.flv' >&{}\n", dir.display(), 3 + i));
        }
        body.push_str("cat >/dev/null\n");
        let sh = script(&dir, "ten.sh", &body);
        let r = start(json!({}), |o| {
            o.ffmpeg_path = sh.clone();
            o.args = vec![];
        }, 10);
        wait_until(|| r.frames_len() >= 10 && r.configs_len() >= 10, 10_000, "a frame on each of the 10 outputs").await;
        r.session.end();
        wait_until(|| r.done(), 10_000, "done").await;
        assert_eq!(r.calls(), vec!["done"]);
        let mut seen = vec![0usize; 10];
        for (i, f) in r.s.frames.borrow().iter() {
            seen[*i] += 1;
            assert_eq!(f.dts, ((*i as u64 * 10 + 1000) * 90) as f64, "output {i}: its own timestamp");
            assert!(f.data.ends_with(&[0x65, 0x80 + *i as u8]), "output {i}: its own payload {:?}", f.data);
            assert!(f.keyframe);
        }
        assert_eq!(seen, vec![1; 10], "one frame per output");
        let mut eofs = r.s.eofs.borrow().clone();
        eofs.sort();
        assert_eq!(eofs, (0..10).collect::<Vec<_>>());
        println!("10 outputs: frames per output {seen:?}, each with its own dts and payload; eofs {eofs:?}");
        assert_released("10 outputs, done", r.pid(), baseline).await;
        let _ = fs::remove_dir_all(&dir);
        after_each().await;
    })
    .await;
}

/// RO (PD3): after `done`: reaped, no zombie, the parent's descriptors back, no active timer.
#[tokio::test]
async fn ro_after_done_nothing_is_left() {
    let _l = lock();
    run(30_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        let r = start(json!({ "mode": "ok", "intervalMs": 10 }), |_| {}, 2);
        for i in 0..5 {
            r.session.write_video(frame(i, 10)).unwrap();
        }
        wait_until(|| r.frames_len() >= 10, 5000, "frames").await;
        let open_running = own_fd_count();
        println!("running: open fds {open_running} (baseline {baseline})");
        assert!(open_running > baseline);
        assert_eq!(evloop::active_timer_count(), 1, "the check interval");
        r.session.end();
        wait_until(|| r.done(), 5000, "done").await;
        assert_eq!(r.calls(), vec!["done"]);
        assert_released("done", r.pid(), baseline).await;
        // closing a finished session does nothing
        r.session.close();
        assert_eq!(evloop::active_timer_count(), 0);
        after_each().await;
    })
    .await;
}

/// RO (PD3): after `failed` (an exit, and a failure the session kills the process for): same assertions.
#[tokio::test]
async fn ro_after_failed_nothing_is_left() {
    let _l = lock();
    run(30_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        // the process exits by itself
        let r = start(json!({ "mode": "exit", "lines": 3, "code": 3 }), |_| {}, 2);
        wait_for(|| r.failure(), 5000, "failure").await;
        assert_eq!(r.calls(), vec!["failed"]);
        assert_released("failed (exit)", r.pid(), baseline).await;
        // an output that is not an FLV: the session kills the process (SIGKILL), the exit follows
        let r = start(json!({ "mode": "badflv" }), |_| {}, 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_for(|| r.failure(), 5000, "failure").await;
        assert_eq!(r.failure().unwrap().kind, SessionFailureKind::FlvParse);
        assert_released("failed (flv_parse, killed)", r.pid(), baseline).await;
        // a process that hangs after end(): the grace timer fails the session and kills the process
        let r = start(json!({ "mode": "hang" }), |o| o.end_grace_ms = Some(300), 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        r.session.end();
        wait_for(|| r.failure(), 5000, "failure").await;
        assert_released("failed (end grace, killed)", r.pid(), baseline).await;
        // a process that cannot be started
        let r = start(
            json!({}),
            |o| o.ffmpeg_path = "/nonexistent/ffmpeg".into(),
            2,
        );
        wait_for(|| r.failure(), 5000, "failure").await;
        wait_until(
            || own_fd_count() == baseline && evloop::active_timer_count() == 0,
            5000,
            "spawn_error: nothing left",
        )
        .await;
        println!(
            "failed (spawn_error): open fds {} (baseline {baseline}); active timers {}",
            own_fd_count(),
            evloop::active_timer_count()
        );
        after_each().await;
    })
    .await;
}

/// RO: `close()` right after a spawn error that is reported later (ENOENT): no callback (Node: `close()` makes `fail` a no-op),
/// no child to signal and so no 2 s SIGKILL timer once the deferred error has been handled.
#[tokio::test]
async fn ro_close_before_the_deferred_spawn_error_leaves_no_timer() {
    let _l = lock();
    run(10_000, async {
        let _c = Cleanup;
        let r = start(
            json!({}),
            |o| o.ffmpeg_path = "/nonexistent/ffmpeg".into(),
            2,
        );
        assert_eq!(r.session.pid(), None);
        r.session.close();
        sleep(50).await; // the microtask ran; far less than the 2000 ms kill grace
        assert_eq!(r.calls(), Vec::<&str>::new());
        assert!(r.failure().is_none() && !r.done());
        assert_eq!(evloop::active_timer_count(), 0, "active engine timers");
        assert_eq!(evloop::timer_table_len(), 0, "timer records");
        after_each().await;
    })
    .await;
}

/// RO (PD3): after `close()` plus the child's exit (SIGTERM ends it; SIGTERM ignored: the SIGKILL timer): same assertions, and
/// the kill timer is gone.
#[tokio::test]
async fn ro_after_close_and_the_child_exit_nothing_is_left() {
    let _l = lock();
    run(30_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        let r = start(json!({ "mode": "ok", "intervalMs": 10 }), |_| {}, 2);
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        r.session.close();
        assert_released("close (SIGTERM)", r.pid(), baseline).await;
        assert_eq!(r.calls(), Vec::<&str>::new());
        let r = start(
            json!({ "mode": "hang", "ignoreTerm": true }),
            |o| o.kill_grace_ms = Some(300),
            2,
        );
        r.session.write_video(frame(0, 10)).unwrap();
        wait_until(|| r.configs_len() == 2, 5000, "configs").await;
        r.session.close();
        assert_eq!(evloop::active_timer_count(), 1, "the SIGKILL timer");
        assert_released("close (SIGTERM ignored, SIGKILL)", r.pid(), baseline).await;
        assert_eq!(r.calls(), Vec::<&str>::new());
        after_each().await;
    })
    .await;
}

/// RO: a handler that closes the session from inside its own callback (the transcoder does this) and a session that is dropped
/// by its owner after `close()` still end cleanly.
#[tokio::test]
async fn ro_close_from_inside_a_handler_and_a_dropped_session() {
    let _l = lock();
    run(30_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        struct Closer {
            session: RefCell<Option<FfmpegSession>>,
            frames: RefCell<usize>,
        }
        impl SessionHandlers for Closer {
            fn config(&self, _: usize, _: &VideoConfig) {}
            fn video(&self, _: usize, _: OutputVideoFrame) {
                *self.frames.borrow_mut() += 1;
                if let Some(s) = self.session.borrow().as_ref() {
                    s.close();
                }
            }
            fn eof(&self, _: usize) {}
            fn failed(&self, _: SessionFailure, _: Vec<String>) {
                panic!("no callback after close()");
            }
            fn done(&self) {
                panic!("no callback after close()");
            }
        }
        let h = Rc::new(Closer {
            session: RefCell::new(None),
            frames: RefCell::new(0),
        });
        let o = base_options(&json!({ "mode": "ok", "intervalMs": 10 }), 2);
        let s = FfmpegSession::new(o, Rc::clone(&h) as Rc<dyn SessionHandlers>).unwrap();
        let pid = s.pid().unwrap();
        *h.session.borrow_mut() = Some(s.clone());
        s.write_video(frame(0, 10)).unwrap();
        wait_until(|| *h.frames.borrow() >= 1, 5000, "a frame").await;
        drop(s);
        *h.session.borrow_mut() = None; // the owner lets go of the session
        assert_released("closed in a handler, dropped", pid, baseline).await;
        after_each().await;
    })
    .await;
}

/// RO: `ptsMs` of `mkv` is computed as Node does (`Math.max(0, Math.round(...))` for video, `Math.round(ptsMs - baseMs)` and the
/// drop of a negative result for audio). The Node session (`$NODE_ENGINE_DIR/dist`, built from v0.1.0) and the Rust session
/// get the same writes (ties at .5, a frame before the base, `-0`, fractional bases, a new cluster after 30 s) with
/// `cat > file` as the "FFmpeg"; the two files must be byte-identical.
#[tokio::test]
async fn ro_input_bytes_equal_the_node_session_ties_negative_zero_and_fractional_base() {
    let _l = lock();
    run(60_000, async {
        let _c = Cleanup;
        let dir = tmp_dir("pts");
        fs::create_dir_all(&dir).unwrap();
        let opus_head = "4f707573486561640102380180bb00000000" .to_string() + "00";
        // (video?, dts, cts, keyframe, len) / (audio, pts, len)
        let ops = json!([
            { "v": true, "dts": 90000, "cts": 0, "key": true, "len": 10 },
            { "v": true, "dts": 90045, "cts": 0, "key": false, "len": 12 },
            { "v": true, "dts": 89955, "cts": 0, "key": false, "len": 5 },
            { "v": true, "dts": 90135, "cts": 0, "key": false, "len": 6 },
            { "v": true, "dts": 93600, "cts": 7200, "key": false, "len": 7 },
            { "v": true, "dts": 90001, "cts": 0, "key": false, "len": 4 },
            { "v": true, "dts": 90000.4, "cts": 44.6, "key": false, "len": 4 },
            { "v": false, "pts": 999.5, "len": 3 },
            { "v": false, "pts": 999.4, "len": 3 },
            { "v": false, "pts": 1000.5, "len": 3 },
            { "v": false, "pts": 1000.49, "len": 3 },
            { "v": false, "pts": 1234.5, "len": 3 },
            { "v": false, "pts": 500, "len": 3 },
            { "v": true, "dts": 2790000, "cts": 0, "key": false, "len": 9 },
            { "v": false, "pts": 31001, "len": 3 },
            { "v": true, "dts": 2880000, "cts": 0, "key": true, "len": 9 },
            { "v": false, "pts": 1.0e5 + 0.5, "len": 3 },
        ]);
        let avcc = AVCC_HEX;
        let node_script = r#"
const { FfmpegSession } = await import(dir + "/dist/transcode/session.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const hex = (h) => Buffer.from(h, "hex");
const tracks = [
  { kind: "video", number: 1, codec: "avc1", codecPrivate: hex(input.avcc), width: 64, height: 64, defaultDurationNs: 33333333 },
  { kind: "audio", number: 2, codec: "opus", codecPrivate: hex(input.opus), sampleRate: 48000, channels: 2, preSkip: 312 },
];
let result = null;
const s = new FfmpegSession(
  { ffmpegPath: input.script, args: [], tracks, videoTrack: 1, audioTrack: 2, baseTicks: input.baseTicks, outputs: [], maxInputBufferMs: 1e9, stallTimeoutMs: 60000, logger: createLogger(() => undefined) },
  { config() {}, video() {}, eof() {}, failed: (f) => { result = { failed: f }; }, done: () => { result = { done: true }; } },
);
for (const op of input.ops) {
  if (op.v) s.writeVideo({ dts: op.dts, cts: op.cts, keyframe: op.key, data: Buffer.alloc(op.len, 7) });
  else s.writeAudio({ ptsMs: op.pts, data: Buffer.alloc(op.len, 9) });
}
s.end();
await new Promise((r) => { const t = setInterval(() => { if (result) { clearInterval(t); r(); } }, 20); });
console.log(JSON.stringify(result));
"#;
        for (k, base_ticks) in [90000.0f64, 91234.5].into_iter().enumerate() {
            let node_out = dir.join(format!("node-{k}.mkv"));
            let rust_out = dir.join(format!("rust-{k}.mkv"));
            let node_sh = script(&dir, &format!("node-{k}.sh"), &format!("cat > '{}'", node_out.display()));
            let rust_sh = script(&dir, &format!("rust-{k}.sh"), &format!("cat > '{}'", rust_out.display()));
            let input = json!({
                "avcc": avcc, "opus": opus_head, "baseTicks": base_ticks, "script": node_sh, "ops": ops,
            });
            let node = helpers::node::run_node(node_script, &input);
            assert_eq!(node, json!({ "done": true }), "the Node session ended");
            // the Rust session with the same writes
            let mut o = base_options(&json!({}), 0);
            o.ffmpeg_path = rust_sh;
            o.args = vec![];
            o.base_ticks = base_ticks;
            o.max_input_buffer_ms = 1_000_000_000;
            o.stall_timeout_ms = 60_000;
            o.tracks.push(MkvTrack::Audio(MkvAudioTrack {
                number: 2,
                codec: MkvAudioCodec::Opus,
                codec_private: Some(Bytes::from(hex(&opus_head))),
                sample_rate: 48000,
                channels: 2,
                pre_skip: Some(312),
            }));
            o.audio_track = Some(2);
            let r = start_with(o);
            for op in ops.as_array().unwrap() {
                if op["v"] == json!(true) {
                    r.session
                        .write_video(OutputVideoFrame {
                            dts: op["dts"].as_f64().unwrap(),
                            cts: op["cts"].as_f64().unwrap(),
                            keyframe: op["key"].as_bool().unwrap(),
                            data: Bytes::from(vec![7u8; op["len"].as_u64().unwrap() as usize]),
                        })
                        .unwrap();
                } else {
                    r.session
                        .write_audio(OutputAudioFrame {
                            pts_ms: op["pts"].as_f64().unwrap(),
                            data: Bytes::from(vec![9u8; op["len"].as_u64().unwrap() as usize]),
                        })
                        .unwrap();
                }
            }
            r.session.end();
            wait_until(|| r.done(), 10_000, "done").await;
            let (a, b) = (fs::read(&node_out).unwrap(), fs::read(&rust_out).unwrap());
            println!("baseTicks {base_ticks}: Node session wrote {} bytes, Rust session {} bytes", a.len(), b.len());
            assert!(a.len() > 100);
            assert_eq!(a, b, "the stdin bytes of the Node and the Rust session (baseTicks {base_ticks})");
        }
        // Node's throw for a timestamp that is not an integer
        let r = start(json!({ "mode": "ok" }), |_| {}, 2);
        let bad = OutputVideoFrame { dts: f64::NAN, cts: 0.0, keyframe: true, data: Bytes::from_static(&[1]) };
        assert_eq!(r.session.write_video(bad).unwrap_err().0, "mkv: bad timestamp NaN");
        after_each().await;
        let _ = fs::remove_dir_all(&dir);
    })
    .await;
}

/// RO (PD3, PD4): stdin broken while the process lives (the child closed its end): the first write that fails ends the stdin,
/// `stdin_error` follows from the 1 s engine timer (not before), the process is killed and nothing is left.
#[tokio::test]
async fn ro_stdin_that_breaks_while_the_process_lives_fails_after_one_second() {
    let _l = lock();
    run(30_000, async {
        let _c = Cleanup;
        let baseline = warm_up().await;
        let dir = tmp_dir("stdin");
        let sh = script(&dir, "closes-stdin.sh", "exec <&-\nexec sleep 30");
        let r = start(
            json!({}),
            |o| {
                o.ffmpeg_path = sh.clone();
                o.args = vec![];
                o.stall_timeout_ms = 60_000;
            },
            2,
        );
        sleep(300).await; // the child has closed its end of stdin
        let t0 = Instant::now();
        r.session.write_video(frame(0, 10)).unwrap();
        sleep(500).await;
        assert_eq!(r.failure(), None, "the failure waits for the 1 s timer");
        wait_for(|| r.failure(), 5000, "stdin_error").await;
        let ms = t0.elapsed().as_millis();
        let f = r.failure().unwrap();
        println!("stdin_error {ms} ms after the failed write: {f:?}");
        assert_eq!(f.kind, SessionFailureKind::StdinError);
        assert_eq!(f.detail, "writing to FFmpeg's stdin failed");
        assert!(ms >= 950, "{ms}");
        assert_eq!(r.calls(), vec!["failed"]);
        assert_released("stdin_error", r.pid(), baseline).await;
        let _ = fs::remove_dir_all(&dir);
        after_each().await;
    })
    .await;
}
