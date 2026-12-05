//! Node's system error names and messages (design P2). No Node source file: the table is `util.getSystemErrorMap()`
//! of Node on Linux (libuv), compiled in from `tests/vectors/nodeerr.json` (written by `tools/vectors/gen.mjs`).

use std::sync::OnceLock;

const TABLE_JSON: &str = include_str!("../tests/vectors/nodeerr.json");

struct Entry {
    errno: i32,
    code: String,
    message: String,
}

fn table() -> &'static [Entry] {
    static TABLE: OnceLock<Vec<Entry>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let v: serde_json::Value =
            serde_json::from_str(TABLE_JSON).expect("tests/vectors/nodeerr.json is valid JSON");
        v["errors"]
            .as_array()
            .expect("errors is an array")
            .iter()
            .map(|e| Entry {
                errno: e["errno"].as_i64().expect("errno") as i32,
                code: e["code"].as_str().expect("code").to_string(),
                message: e["message"].as_str().expect("message").to_string(),
            })
            .collect()
    })
}

/// Node's `[code, message]` of an errno (positive, as `io::Error::raw_os_error` gives it; a negative libuv value is accepted too).
pub fn lookup(errno: i32) -> Option<(&'static str, &'static str)> {
    let key = -i64::from(errno).abs();
    table()
        .iter()
        .find(|e| i64::from(e.errno) == key)
        .map(|e| (e.code.as_str(), e.message.as_str()))
}

/// The `code` of a Node error for this errno (`ENOENT`, `EISDIR`, ...). Unmapped values read like libuv's `uv_err_name`.
pub fn code_name(errno: i32) -> String {
    match lookup(errno) {
        Some((code, _)) => code.to_string(),
        None => format!("Unknown system error {}", -i64::from(errno).abs()),
    }
}

/// `err.code` Node would give for a failed file read, when the error comes from the operating system.
pub fn io_error_code(e: &std::io::Error) -> Option<String> {
    e.raw_os_error().map(code_name)
}

/// Node's `UVExceptionWithHostPort` message: `<syscall> <CODE>: <message>[ <address>[:<port>]]`.
/// With a port > 0 the details are `address:port`; with port 0 (or none) and a non-empty address just the address.
pub fn uv_exception_with_host_port(errno: i32, syscall: &str, address: &str, port: u16) -> String {
    let (code, message) = lookup(errno).unwrap_or(("UNKNOWN", "unknown error"));
    let details = if port > 0 {
        format!(" {address}:{port}")
    } else if !address.is_empty() {
        format!(" {address}")
    } else {
        String::new()
    };
    format!("{syscall} {code}: {message}{details}")
}

/// The message of the error a `listen` call gives, for example `listen EADDRINUSE: address already in use 127.0.0.1:1935`.
pub fn listen_error_message(errno: i32, address: &str, port: u16) -> String {
    uv_exception_with_host_port(errno, "listen", address, port)
}

/// The name Node gives a terminating signal of a child process (`signo_string` of `node.cc`, Linux numbers): the `signal`
/// of the child `close` event (`SIGKILL`, `SIGTERM`, ...). 6 is `SIGABRT` and 29 is `SIGIO` (Node's order); a number Node
/// has no name for (real-time signals) gives an empty string, as Node does.
pub fn signal_name(signal: i32) -> &'static str {
    match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGSTKFLT",
        17 => "SIGCHLD",
        18 => "SIGCONT",
        19 => "SIGSTOP",
        20 => "SIGTSTP",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGURG",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGIO",
        30 => "SIGPWR",
        31 => "SIGSYS",
        _ => "",
    }
}
