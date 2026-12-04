//! Port of the CLI and exit-code part of `node:src/main.ts` (`configPathFromArgv`, the bottom block, the
//! `run().catch` stderr form). Temporary until T7 wires the engine.

use std::io::Write;
use std::process::exit;

use neolab_media_engine::config::load_config_for_start;
use neolab_media_engine::identity::new_boot_id;
use neolab_media_engine::log::create_logger;
use serde_json::json;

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
    let config = match load_config_for_start(path) {
        Ok(c) => c,
        Err(e) => {
            stderr_line(&format!("{e}\n"));
            exit(1);
        }
    };
    // TODO(T7): replace everything below with the engine start (`run(config, path)`).
    let logger = create_logger(None, None, Some(config.log.level));
    let boot_id = new_boot_id();
    logger.info(
        "engine starting",
        &[
            ("nodeId", json!(config.node_id)),
            ("bootId", json!(boot_id)),
        ],
    );
    stderr_line("error: engine not implemented yet (T7)\n");
    exit(1);
}
