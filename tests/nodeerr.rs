//! Rust-only (RO): `nodeerr` against the table and real error messages produced by Node
//! (`tools/vectors/gen.mjs`, `tests/vectors/nodeerr.json`).

use neolab_media_engine::nodeerr::{code_name, io_error_code, listen_error_message, lookup};
use serde_json::Value;

fn vectors() -> Value {
    serde_json::from_str(include_str!("vectors/nodeerr.json")).unwrap()
}

#[test]
fn every_errno_of_the_node_table_maps_to_its_code_and_message() {
    let v = vectors();
    let errors = v["errors"].as_array().unwrap();
    assert!(errors.len() > 50);
    for e in errors {
        let errno = e["errno"].as_i64().unwrap() as i32;
        let want = (e["code"].as_str().unwrap(), e["message"].as_str().unwrap());
        assert_eq!(lookup(-errno), Some(want), "errno {errno}");
        assert_eq!(
            lookup(errno),
            Some(want),
            "errno {errno} (negative libuv value)"
        );
        assert_eq!(code_name(-errno), want.0);
    }
}

#[test]
fn common_linux_errnos_have_their_node_codes() {
    for (errno, code) in [
        (2, "ENOENT"),
        (13, "EACCES"),
        (21, "EISDIR"),
        (98, "EADDRINUSE"),
        (99, "EADDRNOTAVAIL"),
        (24, "EMFILE"),
        (104, "ECONNRESET"),
        (32, "EPIPE"),
    ] {
        assert_eq!(code_name(errno), code);
    }
    assert_eq!(code_name(999_999), "Unknown system error -999999");
    assert_eq!(lookup(0), None);
}

#[test]
fn listen_eaddrinuse_message_matches_the_real_node_message() {
    let v = vectors();
    let l = &v["listen_eaddrinuse"];
    let placeholder = v["listen_port_placeholder"].as_str().unwrap();
    assert_eq!(l["code"], "EADDRINUSE");
    assert_eq!(l["errno"], -98);
    assert_eq!(l["syscall"], "listen");
    let address = l["address"].as_str().unwrap();
    let template = l["message"].as_str().unwrap();
    assert!(template.contains(placeholder));
    for port in [1935u16, 8080, 40000, 65535, 1] {
        assert_eq!(
            listen_error_message(98, address, port),
            template.replace(placeholder, &port.to_string())
        );
    }
    assert_eq!(
        listen_error_message(98, "127.0.0.1", 1935),
        "listen EADDRINUSE: address already in use 127.0.0.1:1935"
    );
}

#[test]
fn listen_message_without_port_or_address_follows_node() {
    assert_eq!(
        listen_error_message(13, "0.0.0.0", 0),
        "listen EACCES: permission denied 0.0.0.0"
    );
    assert_eq!(
        listen_error_message(13, "", 0),
        "listen EACCES: permission denied"
    );
    assert_eq!(
        listen_error_message(98, "::", 1935),
        "listen EADDRINUSE: address already in use :::1935"
    );
    assert_eq!(
        listen_error_message(123_456, "h", 1),
        "listen UNKNOWN: unknown error h:1"
    );
}

#[test]
fn reading_a_missing_file_and_a_directory_gives_the_node_codes() {
    let v = vectors();
    let codes = &v["fs_read_codes"];
    let missing = std::fs::read("/nonexistent-t3-dir/missing.json").unwrap_err();
    assert_eq!(
        io_error_code(&missing).as_deref(),
        codes["missingFile"].as_str()
    );
    let dir = std::fs::read(std::env::temp_dir()).unwrap_err();
    assert_eq!(io_error_code(&dir).as_deref(), codes["directory"].as_str());
    assert_eq!(io_error_code(&std::io::Error::other("x")), None);
}
