//! R1.8: an FFmpeg child never outlives the engine. The engine binary runs with `transcode.encoder = cpu`, a real FFmpeg
//! publishes an H.264 stream whose hook answer asks for a ladder, and the engine starts its transcoding FFmpeg; the FFmpeg
//! child is stopped (SIGSTOP, so it cannot end by itself on the EOF of its stdin) and the engine is killed with SIGKILL (no
//! shutdown path runs); the FFmpeg child must be gone shortly after (`PR_SET_PDEATHSIG`).
//! Needs `ffmpeg` with libx264 and `node` (for the hook server) on `PATH`, like the other process tests.

mod helpers;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use helpers::harness::{PublishOptions, STREAM_KEY, run, spawn_ffmpeg_with};
use helpers::hook_server::HookServer;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_neolab-media-engine");

/// The pids whose parent is `ppid` (`/proc/<pid>/stat`, field 4) with their command lines (NUL as space).
fn children_of(ppid: u32) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // "pid (comm) S ppid ...": comm may contain spaces and parentheses, so split after the last ')'.
        let rest = &stat[stat.rfind(')').unwrap() + 2..];
        let mut f = rest.split(' ');
        let (_state, parent) = (f.next(), f.next().and_then(|p| p.parse::<u32>().ok()));
        if parent != Some(ppid) {
            continue;
        }
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        out.push((pid, String::from_utf8_lossy(&cmd).replace('\0', " ")));
    }
    out
}

/// The process is gone (a zombie that nobody reaped yet counts as gone: it does not run any more).
fn is_gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(s) => s[s.rfind(')').unwrap() + 2..].starts_with('Z'),
    }
}

struct KillOnDrop(Vec<u32>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for p in &self.0 {
            unsafe { libc::kill(*p as i32, libc::SIGKILL) };
        }
    }
}

#[tokio::test]
async fn the_transcoding_ffmpeg_dies_with_the_engine_killed_by_sigkill() {
    run(60000, async {
        let hook = HookServer::start(
            "HOOKSECRET-orphan",
            json!({ STREAM_KEY: { "streamId": "s1", "transcode": [{ "height": 360, "bitrate": 800000, "maxFrameRate": 30 }] } }),
        )
        .await;
        let mut c: Value =
            serde_json::from_str(&std::fs::read_to_string("config.example.json").unwrap()).unwrap();
        for s in ["rtmp", "http", "control"] {
            c[s]["host"] = json!("127.0.0.1");
            c[s]["port"] = json!(0);
        }
        c["hook"]["url"] = json!(hook.url());
        c["hook"]["secret"] = json!("HOOKSECRET-orphan");
        c["http"]["shieldSecret"] = json!("shield-secret");
        c["events"]["url"] = json!(format!("{}events", hook.url()));
        c["metrics"] = json!({ "enabled": false });
        c["transcode"]["encoder"] = json!("cpu");
        c["transcode"]["maxEncoders"] = json!(4);
        let cfg = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("transcode-orphan-{}.json", std::process::id()));
        std::fs::write(&cfg, serde_json::to_string(&c).unwrap()).unwrap();

        let mut engine = Command::new(BIN)
            .arg("--config")
            .arg(&cfg)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let engine_pid = engine.id();
        let mut guard = KillOnDrop(vec![engine_pid]);
        let mut out = BufReader::new(engine.stdout.take().unwrap());
        let port = loop {
            let mut line = String::new();
            assert!(out.read_line(&mut line).unwrap() > 0, "engine exited early");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["msg"] == "rtmp listening" {
                break v["port"].as_u64().unwrap() as u16;
            }
        };
        // keep reading so the engine never blocks on a full stdout pipe
        std::thread::spawn(move || for _ in out.lines().map_while(Result::ok) {});

        let _publisher = spawn_ffmpeg_with(
            port,
            STREAM_KEY,
            &[],
            PublishOptions {
                size: Some("640x480".to_string()),
                gop: Some(25),
                ..Default::default()
            },
        );

        // the transcoding session reads Matroska from stdin (`-f matroska -i pipe:0`); probes are `ffmpeg -version`
        let start = Instant::now();
        let child = loop {
            if let Some((pid, _)) = children_of(engine_pid)
                .into_iter()
                .find(|(_, cmd)| cmd.contains("pipe:0"))
            {
                break pid;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the engine never started its FFmpeg session"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        guard.0.push(child);
        // A running FFmpeg would end by itself when its stdin closes with the engine; a stopped one never notices (SIGKILL
        // still reaches a stopped process), so only the parent-death signal can end it.
        unsafe { libc::kill(child as i32, libc::SIGSTOP) };

        unsafe { libc::kill(engine_pid as i32, libc::SIGKILL) };
        engine.wait().unwrap();
        let killed = Instant::now();
        while !is_gone(child) {
            assert!(
                killed.elapsed() < Duration::from_secs(2),
                "the FFmpeg child {child} is still alive 2 s after the engine was killed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_file(&cfg);
    })
    .await;
}
