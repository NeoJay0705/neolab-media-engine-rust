//! Port of the CLI and exit-code part of `node:src/main.ts` (`configPathFromArgv`, the bottom block, the
//! `run().catch` stderr form). The engine itself is `neolab_media_engine::engine::run`.
//!
//! One engine thread (design N1): a tokio `current_thread` runtime and a `LocalSet`.

use std::io::Write;
use std::process::exit;

use neolab_media_engine::config::load_config;
use neolab_media_engine::engine;
use neolab_media_engine::log;

fn config_path_from_argv(argv: &[String]) -> Option<&str> {
    let i = argv.iter().position(|a| a == "--config")?;
    let v = argv.get(i + 1)?;
    if v.starts_with("--") { None } else { Some(v) }
}

fn stderr_line(text: &str) {
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(text.as_bytes());
    let _ = e.flush();
}

/// R1.4 (design D4): raises the soft `RLIMIT_NOFILE` to the hard limit (Node does the same at start), so that many
/// connections do not hit `EMFILE` at the shell default of 1024. Failures are ignored.
///
/// A hard limit of `RLIM_INFINITY` is not copied to the soft limit: an unlimited soft limit makes every loop over all
/// descriptors (closing inherited fds in a child, for example) run to infinity-ish counts, and the kernel refuses values
/// above `fs.nr_open` anyway. In that case the soft limit is raised to `UNLIMITED_HARD_TARGET` when it is lower, and left
/// unchanged when it is already at or above that (or unlimited).
fn raise_nofile_limit() {
    const UNLIMITED_HARD_TARGET: libc::rlim_t = 1_048_576;
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `lim` is a valid, writable `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return;
    }
    let target = if lim.rlim_max == libc::RLIM_INFINITY {
        UNLIMITED_HARD_TARGET
    } else {
        lim.rlim_max
    };
    if lim.rlim_cur != libc::RLIM_INFINITY && lim.rlim_cur < target {
        lim.rlim_cur = target;
        // SAFETY: `lim` is a valid `rlimit`; a failure leaves the limit unchanged and is ignored.
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
    }
}

fn main() {
    // Node decodes argv as UTF-8 with replacement characters.
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some(path) = config_path_from_argv(&argv) else {
        stderr_line("error: missing --config <path>\n");
        exit(1);
    };
    let config = match load_config(path) {
        Ok(c) => c,
        Err(e) => {
            stderr_line(&format!("{e}\n"));
            exit(1);
        }
    };
    raise_nofile_limit();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            stderr_line(&format!("error: {e}\n"));
            exit(1);
        }
    };
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // `run(config, path).catch(...)`: a failure prints `error: <message>` and exits 1.
        if let Err(e) = engine::run(config, path).await {
            stderr_line(&format!("error: {e}\n"));
            log::exit(1);
        }
        // The listeners and the signal handlers keep the engine alive; `closing` exits the process.
        std::future::pending::<()>().await;
    });
}
