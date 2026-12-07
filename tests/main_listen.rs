//! Process tests of the started binary: R1.4 (open-file limit), R1.5 (listen backlog), R1.12 (SIGTERM right after the first
//! `listening` line).

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_neolab-media-engine");

fn startable(flush_timeout_ms: u64) -> Value {
    let mut c: Value =
        serde_json::from_str(&std::fs::read_to_string("config.example.json").unwrap()).unwrap();
    for k in ["rtmp", "http", "control"] {
        c[k]["host"] = json!("127.0.0.1");
        c[k]["port"] = json!(0);
    }
    c["http"]["shieldSecret"] = json!("shield-secret");
    c["metrics"] = json!({ "enabled": true, "host": "127.0.0.1", "port": 0 });
    c["shutdown"]["flushTimeoutMs"] = json!(flush_timeout_ms);
    c
}

struct Cfg(PathBuf);
impl Cfg {
    fn new(name: &str, c: &Value) -> Cfg {
        let p = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("main-listen-{}-{name}.json", std::process::id()));
        std::fs::write(&p, serde_json::to_string(c).unwrap()).unwrap();
        Cfg(p)
    }
}
impl Drop for Cfg {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn spawn(cfg: &Cfg, soft_nofile: Option<libc::rlim_t>) -> Child {
    let mut cmd = Command::new(BIN);
    cmd.arg("--config")
        .arg(&cfg.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(soft) = soft_nofile {
        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let mut l = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && soft < l.rlim_max {
                    l.rlim_cur = soft;
                    libc::setrlimit(libc::RLIMIT_NOFILE, &l);
                }
                Ok(())
            });
        }
    }
    cmd.spawn().unwrap()
}

/// Reads stdout lines up to and including the first whose `msg` is `until`; returns the parsed lines.
fn read_until(out: &mut impl BufRead, until: &str) -> Vec<Value> {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "EOF before {until}");
        let v: Value = serde_json::from_str(&line).unwrap();
        let done = v["msg"] == until;
        lines.push(v);
        if done {
            return lines;
        }
    }
}

fn port_of(lines: &[Value], msg: &str) -> u16 {
    lines.iter().find(|l| l["msg"] == msg).unwrap()["port"]
        .as_u64()
        .unwrap() as u16
}

fn limit_of(pid: u32, name: &str) -> (String, String) {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = limits.lines().find(|l| l.starts_with(name)).unwrap();
    let f: Vec<&str> = line[name.len()..].split_whitespace().collect();
    (f[0].to_string(), f[1].to_string())
}

fn stop(mut child: Child) {
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let _ = child.wait();
}

/// R1.4: the soft open-file limit equals the hard limit at run time, although the process was started with a soft limit of
/// 1024 (when the hard limit is "unlimited" the engine uses 1048576, see `raise_nofile_limit` in `src/main.rs`).
#[test]
fn soft_nofile_limit_is_raised_to_the_hard_limit() {
    let cfg = Cfg::new("nofile", &startable(100));
    let mut child = spawn(&cfg, Some(1024));
    let mut out = BufReader::new(child.stdout.take().unwrap());
    read_until(&mut out, "rtmp listening");
    let (soft, hard) = limit_of(child.id(), "Max open files");
    stop(child);
    if hard == "unlimited" {
        assert!(
            soft == "unlimited" || soft.parse::<u64>().unwrap() >= 1_048_576,
            "soft {soft}"
        );
    } else {
        assert_eq!(soft, hard);
    }
}

/// R1.5: LISTEN sockets of rtmp, http, control (and metrics) show a backlog (`ss -ltn` Send-Q) of
/// min(1024, net.core.somaxconn).
#[test]
fn listen_backlog_is_1024_or_the_kernel_limit() {
    let somaxconn: u32 = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let expected = somaxconn.min(1024);
    let cfg = Cfg::new("backlog", &startable(100));
    let mut child = spawn(&cfg, None);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let lines = read_until(&mut out, "rtmp listening");
    let ss = Command::new("ss").arg("-ltn").output().unwrap();
    let ss = String::from_utf8_lossy(&ss.stdout).into_owned();
    stop(child);
    for msg in [
        "rtmp listening",
        "http listening",
        "control listening",
        "metrics listening",
    ] {
        let port = port_of(&lines, msg);
        let suffix = format!("127.0.0.1:{port}");
        let row = ss
            .lines()
            .find(|l| l.split_whitespace().nth(3) == Some(suffix.as_str()))
            .unwrap_or_else(|| panic!("{msg}: no LISTEN row for {suffix} in\n{ss}"));
        let f: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(f[0], "LISTEN", "{msg}");
        assert_eq!(f[2], expected.to_string(), "{msg}: Send-Q (backlog): {row}");
    }
}

/// R1.12: SIGTERM sent as soon as the first `listening` line is read always takes the graceful path (exit 0).
#[test]
fn sigterm_right_after_the_first_listening_line_exits_0() {
    let cfg = Cfg::new("sigterm", &startable(100));
    for i in 0..20 {
        let mut child = spawn(&cfg, None);
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "run {i}: EOF");
            if line.contains("listening") {
                break;
            }
        }
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
        let mut err = String::new();
        std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut err).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(
            status.code(),
            Some(0),
            "run {i}: {status:?}\nstdout rest: {rest}\nstderr: {err}"
        );
    }
}
