//! RO (M3 addendum §4, class (d)): the child-process rules of `default_probe_runner` (PD2, PD3, PD5; `src/transcode/probe.rs`)
//! against fake FFmpeg scripts. The Node tests run the real runner only in `test/transcode-process.test.ts` (V12, black box,
//! run against the binary); the stdio, reaping and leak assertions have no Node counterpart.
//!
//! The cases read process-wide state (the children of this process, its socket count; every tokio runtime of the test binary
//! holds sockets of its own), so they are one test that runs them in order.

mod helpers;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use helpers::harness::run;
use neolab_media_engine::transcode::probe::{ProbeOutcome, default_probe_runner};

/// A script `#!/bin/sh` + `body`, executable, in `CARGO_TARGET_TMPDIR`.
fn script(name: &str, body: &str) -> String {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("probe-runner-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p.to_str().unwrap().to_string()
}

/// Pids of the children of this process (every thread's `children` list).
fn children() -> Vec<u32> {
    let mut v = Vec::new();
    for t in fs::read_dir("/proc/self/task").unwrap() {
        let p = t.unwrap().path().join("children");
        if let Ok(s) = fs::read_to_string(p) {
            v.extend(s.split_whitespace().map(|x| x.parse::<u32>().unwrap()));
        }
    }
    v
}

/// `/proc/<pid>/fd`: (fd number, link target), sorted.
fn fds_of(pid: &str) -> Vec<(u32, String)> {
    let mut v: Vec<(u32, String)> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|e| {
            let e = e.ok()?;
            let n = e.file_name().to_str()?.parse::<u32>().ok()?;
            let t = fs::read_link(e.path()).ok()?;
            Some((n, t.to_string_lossy().into_owned()))
        })
        .collect();
    v.sort();
    v
}

/// The number of sockets of this process.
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

/// Kills the child when a failed assertion unwinds, so that it cannot disturb the next case.
struct KillOnDrop(u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0 as i32, libc::SIGKILL) };
    }
}

async fn until(what: &str, ms: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_millis(ms);
    while !f() {
        assert!(Instant::now() < end, "timeout: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn probe(path: &str, timeout_ms: u64) -> ProbeOutcome {
    default_probe_runner(path, &["-version"], timeout_ms)
        .await
        .unwrap()
}

fn detail(o: &ProbeOutcome) -> &str {
    assert!(!o.ok, "expected a failure, got {o:?}");
    o.detail.as_deref().unwrap()
}

/// PD2: the stdio of the probe child as seen from `/proc`: stdin and stdout `/dev/null`, stderr a socket whose child end is
/// blocking, nothing else open; the parent holds exactly one new socket (its end), not two.
async fn pd2_child_stdio_is_dev_null_dev_null_and_a_blocking_socket_and_the_parent_keeps_one_end() {
    {
        let sleeper = script("sleeper.sh", "exec sleep 30");
        let before = own_sockets();
        // what this process holds open (the test runner's environment may leave descriptors without CLOEXEC; a child
        // inherits those, and only those, beyond fds 0, 1, 2)
        let inherited: Vec<(u32, String)> =
            fds_of("self").into_iter().filter(|(n, _)| *n > 2).collect();
        let fut = default_probe_runner(&sleeper, &["-version"], 30_000);
        let pids = children();
        let pid = pids[0];
        let _kill = KillOnDrop(pid);
        assert_eq!(pids.len(), 1, "one child: {pids:?}");
        // `exec sleep`: wait until the script has exec'ed (its fds are then the ones of the final program)
        until("exec", 5000, || {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "sleep")
        })
        .await;
        let fds = fds_of(&pid.to_string());
        println!("probe child {pid} /proc/{pid}/fd: {fds:?}");
        let extra: Vec<&(u32, String)> = fds.iter().filter(|(n, _)| *n > 2).collect();
        assert!(
            extra.iter().all(|e| inherited.contains(e)),
            "no descriptor beyond 0, 1, 2 except those this process already had: {extra:?}"
        );
        assert!(
            extra.iter().all(|(_, t)| !t.starts_with("socket:")),
            "no socket besides stderr: {extra:?}"
        );
        assert_eq!((fds[0].0, fds[0].1.as_str()), (0, "/dev/null"));
        assert_eq!((fds[1].0, fds[1].1.as_str()), (1, "/dev/null"));
        assert_eq!(fds[2].0, 2);
        assert!(fds[2].1.starts_with("socket:["), "stderr: {}", fds[2].1);
        let flags = fd_flags(pid, 2);
        println!("child fd 2 flags (octal) {flags:o}; O_NONBLOCK is 4000");
        assert_eq!(flags & 0o4000, 0, "the child end is blocking");
        assert_eq!(
            own_sockets(),
            before + 1,
            "the parent closed its copy of the child end after the spawn"
        );
        // kill it: the outcome is the signal exit, the child is reaped, the parent end is closed
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        let o = fut.await.unwrap();
        assert_eq!(detail(&o), "exit signal SIGKILL");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "reaped: no zombie"
        );
        assert_eq!(own_sockets(), before, "the parent end is closed");
        assert!(children().is_empty());
    }
}

/// PD2: stdin is `/dev/null` (EOF at once).
async fn pd2_stdin_is_at_end_of_file() {
    {
        let p = script("stdin.sh", "if read x; then exit 4; fi\nexit 0");
        assert_eq!(probe(&p, 10_000).await, ProbeOutcome::ok());
    }
}

/// PD5: `exit <code>` with the last 3 stderr lines joined by ` | `; success has no detail; `exit signal <NAME>`.
async fn pd5_exit_details() {
    {
        let ok = script("ok.sh", "echo noise >&2\nexit 0");
        assert_eq!(probe(&ok, 10_000).await, ProbeOutcome::ok());
        let fail = script(
            "fail.sh",
            "for i in 1 2 3 4 5; do echo line$i >&2; done\nexit 3",
        );
        assert_eq!(
            detail(&probe(&fail, 10_000).await),
            "exit 3: line3 | line4 | line5"
        );
        let quiet = script("quiet.sh", "exit 7");
        assert_eq!(detail(&probe(&quiet, 10_000).await), "exit 7");
        let blank = script(
            "blank.sh",
            "printf '\\n\\n  a\\n\\nb  \\n\\n\\n' >&2\nexit 1",
        );
        // JS: "  a\n\nb  ".trim() is "a\n\nb" -> lines "a", "", "b"
        assert_eq!(detail(&probe(&blank, 10_000).await), "exit 1: a |  | b");
        for (sig, name) in [
            (15, "SIGTERM"),
            (9, "SIGKILL"),
            (6, "SIGABRT"),
            (11, "SIGSEGV"),
        ] {
            let s = script(
                &format!("sig{sig}.sh"),
                &format!("echo dying >&2\nkill -{sig} $$"),
            );
            assert_eq!(
                detail(&probe(&s, 10_000).await),
                format!("exit signal {name}: dying")
            );
        }
    }
}

/// PD5: the tail is 2000 characters; a stderr that ends the stream after the exit is still read to its end (Node `close`).
async fn pd5_stderr_tail_is_2000_characters_and_read_to_the_end() {
    {
        let p = script(
            "long.sh",
            // 5000 x, then (after the shell is gone) the end of stderr comes from the exit: one line of 5000 characters
            "i=0; while [ $i -lt 100 ]; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; i=$((i+1)); done\nprintf 'END' >&2\nexit 1",
        );
        let o = probe(&p, 10_000).await;
        let d = detail(&o);
        let tail = d.strip_prefix("exit 1: ").unwrap();
        assert_eq!(tail.len(), 2000);
        assert!(tail.ends_with("xEND"));
        // a grandchild keeps writing after the shell exited: the result waits for the end of stderr
        let late = script("late.sh", "(sleep 0.3; echo late >&2) &\nexit 1");
        let t0 = Instant::now();
        let o = probe(&late, 10_000).await;
        assert!(
            t0.elapsed() >= Duration::from_millis(250),
            "decided at the stderr end, not at the exit"
        );
        assert_eq!(detail(&o), "exit 1: late");
    }
}

/// PD5: `cannot run <path>: <CODE>` with Node's code names.
async fn pd5_cannot_run_uses_node_errno_code_names() {
    {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let missing = dir.join("no-such-ffmpeg").to_str().unwrap().to_string();
        assert_eq!(
            detail(&probe(&missing, 10_000).await),
            format!("cannot run {missing}: ENOENT")
        );
        let plain = dir.join(format!("not-executable-{}", std::process::id()));
        fs::write(&plain, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        let p = plain.to_str().unwrap();
        assert_eq!(
            detail(&probe(p, 10_000).await),
            format!("cannot run {p}: EACCES")
        );
        let d = dir.to_str().unwrap();
        assert_eq!(
            detail(&probe(d, 10_000).await),
            format!("cannot run {d}: EACCES")
        );
        assert_eq!(
            detail(&probe("no-such-ffmpeg-on-the-path", 10_000).await),
            "cannot run no-such-ffmpeg-on-the-path: ENOENT"
        );
        // Node refuses a NUL byte before it spawns (the promise rejects with this text)
        let e = default_probe_runner("a\0b", &[], 1000).await.unwrap_err();
        assert_eq!(
            e,
            "The argument 'file' must be a string without null bytes. Received 'a\\x00b'"
        );
        assert!(children().is_empty());
        let _ = fs::remove_file(plain);
    }
}

/// PD3: the timeout kills a live child (SIGKILL), decides at once (`timed out after <ms> ms`) and the child is reaped
/// afterwards; nothing is left open.
async fn pd3_timeout_kills_a_live_child_decides_at_once_and_the_child_is_reaped() {
    {
        let sleeper = script("sleeper-t.sh", "exec sleep 30");
        let before = own_sockets();
        let t0 = Instant::now();
        let fut = default_probe_runner(&sleeper, &["-version"], 300);
        let pid = children()[0];
        let o = fut.await.unwrap();
        assert_eq!(detail(&o), "timed out after 300 ms");
        assert!(t0.elapsed() < Duration::from_secs(5));
        until("reap", 5000, || {
            !std::path::Path::new(&format!("/proc/{pid}")).exists()
        })
        .await;
        until("close", 5000, || own_sockets() == before).await;
        assert!(children().is_empty());
    }
}

/// PD3: the timeout after the child has exited (a grandchild keeps stderr open) sends no signal, decides at once, and the
/// result slot is not overwritten when stderr ends later; the parent end is released after the decision.
async fn pd3_timeout_after_the_exit_sends_no_signal_and_releases_the_socket() {
    {
        // the shell exits at once; its `sleep` keeps fd 2 open for 3 s
        let p = script("grandchild.sh", "sleep 3 &\nexit 0");
        let before = own_sockets();
        let o = probe(&p, 300).await;
        assert_eq!(detail(&o), "timed out after 300 ms");
        // the shell is reaped, the parent end of stderr is closed although the grandchild still holds the other end
        until("socket released", 2000, || own_sockets() == before).await;
        assert!(
            children().is_empty(),
            "the shell was reaped: {:?}",
            children()
        );
    }
}

#[tokio::test]
async fn probe_runner_child_process_rules() {
    run(120_000, async {
        pd2_child_stdio_is_dev_null_dev_null_and_a_blocking_socket_and_the_parent_keeps_one_end()
            .await;
        pd2_stdin_is_at_end_of_file().await;
        pd5_exit_details().await;
        pd5_stderr_tail_is_2000_characters_and_read_to_the_end().await;
        pd5_cannot_run_uses_node_errno_code_names().await;
        pd3_timeout_kills_a_live_child_decides_at_once_and_the_child_is_reaped().await;
        pd3_timeout_after_the_exit_sends_no_signal_and_releases_the_socket().await;
    })
    .await;
}
