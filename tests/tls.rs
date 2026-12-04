//! RT/RO: `src/tls.rs` against the Node engine (`src/tls/index.ts`, built in `$NODE_ENGINE_DIR/dist`; default
//! `../neolab-media-engine` next to this repository). Certificates and keys are generated with the `openssl` CLI into a temp
//! directory; for every case the text of the Rust `TlsError` (or `OK`) is compared with what Node's `loadTlsMaterial`
//! gives for the same files, obtained by one `node` subprocess run at test time.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use neolab_media_engine::tls::{TlsPaths, load_tls_material};

fn openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl CLI");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `openssl req -x509` with a new key of the given kind: files `<n>.crt` and `<n>.key` (PKCS#8 PEM).
fn make_pair(dir: &Path, n: &str, key_args: &[&str]) {
    let mut args = vec!["req", "-x509", "-nodes", "-days", "2", "-subj", "/CN=t4a"];
    args.extend_from_slice(key_args);
    let (crt, key) = (format!("{n}.crt"), format!("{n}.key"));
    args.extend_from_slice(&["-keyout", &key, "-out", &crt]);
    openssl(dir, &args);
}

struct Case {
    label: &'static str,
    cert: PathBuf,
    key: PathBuf,
}

fn node_dir() -> String {
    std::env::var("NODE_ENGINE_DIR").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../neolab-media-engine").to_string()
    })
}

const NODE_SCRIPT: &str = r#"
const dir = process.argv[1];
const { loadTlsMaterial } = await import(dir + "/dist/tls/index.js");
let input = "";
for await (const c of process.stdin) input += c;
const out = JSON.parse(input).map(({ name, certPath, keyPath }) => {
  try { loadTlsMaterial(name, { certPath, keyPath }); return "OK"; } catch (e) { return e.message; }
});
process.stdout.write(JSON.stringify(out));
"#;

fn node_texts(cases: &[Case], name: &str) -> Vec<String> {
    let input: Vec<serde_json::Value> = cases
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": name,
                "certPath": c.cert.to_str().unwrap(),
                "keyPath": c.key.to_str().unwrap(),
            })
        })
        .collect();
    let mut child = Command::new("node")
        .args(["--input-type=module", "-e", NODE_SCRIPT, &node_dir()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("node");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&input).unwrap().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "node: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn rust_text(name: &str, c: &Case) -> String {
    match load_tls_material(
        name,
        &TlsPaths {
            cert_path: c.cert.to_str().unwrap(),
            key_path: c.key.to_str().unwrap(),
        },
    ) {
        Ok(_) => "OK".to_string(),
        Err(e) => e.message,
    }
}

#[test]
fn tls_error_texts_are_identical_to_node() {
    let dir = std::env::temp_dir().join(format!("t4a-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.as_path();

    make_pair(
        d,
        "ec",
        &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"],
    );
    make_pair(
        d,
        "ec2",
        &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"],
    );
    make_pair(d, "rsa", &["-newkey", "rsa:2048"]);
    make_pair(d, "ed", &["-newkey", "ed25519"]);
    // other key encodings
    openssl(d, &["ec", "-in", "ec.key", "-out", "ec-sec1.key"]); // "BEGIN EC PRIVATE KEY"
    openssl(
        d,
        &[
            "rsa",
            "-in",
            "rsa.key",
            "-traditional",
            "-out",
            "rsa-pkcs1.key",
        ],
    ); // "BEGIN RSA PRIVATE KEY"
    openssl(
        d,
        &[
            "pkey",
            "-in",
            "ec.key",
            "-aes256",
            "-passout",
            "pass:x",
            "-out",
            "ec-enc.key",
        ],
    );
    openssl(
        d,
        &["x509", "-in", "ec.crt", "-outform", "DER", "-out", "ec.der"],
    );
    openssl(
        d,
        &[
            "pkey",
            "-in",
            "ec.key",
            "-outform",
            "DER",
            "-out",
            "ec-key.der",
        ],
    );
    let cat = |out: &str, parts: &[&str]| {
        let mut v = Vec::new();
        for p in parts {
            v.extend(std::fs::read(d.join(p)).unwrap());
        }
        std::fs::write(d.join(out), v).unwrap();
    };
    cat("chain.crt", &["ec.crt", "ec2.crt"]);
    cat("ec-both.pem", &["ec.crt", "ec.key"]);
    cat("ec-key-first.pem", &["ec.key", "ec.crt"]);
    std::fs::write(d.join("garbage.txt"), b"this is not a certificate\n").unwrap();
    std::fs::write(d.join("empty.txt"), b"").unwrap();
    std::fs::write(
        d.join("badpem.crt"),
        b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    std::fs::write(
        d.join("badpem.key"),
        b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    std::fs::create_dir(d.join("adir")).unwrap();

    let p = |n: &str| d.join(n);
    let case = |label, cert: &str, key: &str| Case {
        label,
        cert: p(cert),
        key: p(key),
    };
    let cases = vec![
        case("valid EC pair", "ec.crt", "ec.key"),
        case("valid RSA 2048 pair", "rsa.crt", "rsa.key"),
        case("valid Ed25519 pair", "ed.crt", "ed.key"),
        case("valid EC pair, SEC1 key", "ec.crt", "ec-sec1.key"),
        case("valid RSA pair, PKCS#1 key", "rsa.crt", "rsa-pkcs1.key"),
        case("DER certificate", "ec.der", "ec.key"),
        case("DER key (Node: PEM only)", "ec.crt", "ec-key.der"),
        case("chain file as certificate", "chain.crt", "ec.key"),
        case("cert and key in one file", "ec-both.pem", "ec-both.pem"),
        case(
            "key before cert in one file",
            "ec-key-first.pem",
            "ec-key-first.pem",
        ),
        case("encrypted key", "ec.crt", "ec-enc.key"),
        case("missing cert file", "nope.crt", "ec.key"),
        case("missing key file", "ec.crt", "nope.key"),
        case("missing both (cert reported)", "nope.crt", "nope.key"),
        case("directory as key", "ec.crt", "adir"),
        case("directory as cert", "adir", "ec.key"),
        case("garbage cert", "garbage.txt", "ec.key"),
        case("garbage key", "ec.crt", "garbage.txt"),
        case("empty cert", "empty.txt", "ec.key"),
        case("empty key", "ec.crt", "empty.txt"),
        case("PEM cert block with bad contents", "badpem.crt", "ec.key"),
        case("PEM key block with bad contents", "ec.crt", "badpem.key"),
        case("key file as cert", "ec.key", "ec.key"),
        case("cert file as key", "ec.crt", "ec.crt"),
        case(
            "mismatched pair (EC cert, other EC key)",
            "ec.crt",
            "ec2.key",
        ),
        case("mismatched pair (EC cert, RSA key)", "ec.crt", "rsa.key"),
        case("mismatched pair (RSA cert, EC key)", "rsa.crt", "ec.key"),
    ];

    for name in ["rtmps", "http.tls"] {
        let node = node_texts(&cases, name);
        assert_eq!(node.len(), cases.len());
        let mut report = String::new();
        let mut bad = 0;
        for (c, n) in cases.iter().zip(&node) {
            let r = rust_text(name, c);
            let same = &r == n;
            if !same {
                bad += 1;
            }
            report.push_str(&format!(
                "{} {name}/{}\n    node: {}\n    rust: {}\n",
                if same { "same " } else { "DIFF " },
                c.label,
                n.replace(d.to_str().unwrap(), "<dir>"),
                r.replace(d.to_str().unwrap(), "<dir>")
            ));
        }
        if std::env::var("TLS_REPORT").is_ok() {
            println!("{report}");
        }
        assert_eq!(bad, 0, "TLS texts differ from Node:\n{report}");
    }
    // The expected outcomes themselves (guards against both sides failing the same wrong way).
    let node = node_texts(&cases, "rtmps");
    let oks: Vec<&str> = cases
        .iter()
        .zip(&node)
        .filter(|(_, n)| *n == "OK")
        .map(|(c, _)| c.label)
        .collect();
    assert!(oks.contains(&"valid EC pair") && oks.contains(&"DER certificate"));
    assert!(node.iter().any(|n| n.contains("does not match")));
    assert!(
        node.iter()
            .any(|n| n.contains("cannot read certPath file") && n.ends_with("ENOENT"))
    );
    assert!(
        node.iter()
            .any(|n| n.contains("cannot read keyPath file") && n.ends_with("EISDIR"))
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
