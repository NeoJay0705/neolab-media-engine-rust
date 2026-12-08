//! R1.3 (design D3) lint: engine tasks start through `task::spawn` (panic guard); `spawn_local(`, `spawn_local::<`,
//! `spawn_blocking(`, `spawn_blocking::<`, `tokio::spawn(`, `tokio::spawn::<`, `tokio::task::spawn(` and
//! `tokio::task::spawn::<` may appear only in `src/task.rs` (text after `//` on a line is ignored).

use std::path::{Path, PathBuf};

const FORBIDDEN: [&str; 8] = [
    "spawn_local(",
    "spawn_local::<",
    "tokio::spawn(",
    "tokio::spawn::<",
    "tokio::task::spawn(",
    "tokio::task::spawn::<",
    "spawn_blocking(",
    "spawn_blocking::<",
];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn spawns_only_in_task_module() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    assert!(
        files.len() > 20,
        "scan found too few files: {}",
        files.len()
    );
    let mut bad = Vec::new();
    for f in files {
        if f == src.join("task.rs") {
            continue;
        }
        for (i, line) in std::fs::read_to_string(&f).unwrap().lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if FORBIDDEN.iter().any(|p| code.contains(p)) {
                bad.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "use crate::task::spawn instead:\n{}",
        bad.join("\n")
    );
}
