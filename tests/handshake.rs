//! RO: the digest ("complex") handshake of `src/rtmp/handshake.rs` (the simple one is covered by `tests/chunk.rs`, the
//! translation of Node's `chunk.test.ts`). The C1 digests and the checks of S1/S2 are computed here independently of the
//! module. The Node engine (`$NODE_ENGINE_DIR/dist/rtmp/handshake.js`) answers the same C1 and its answer must pass the
//! same checks, so the checks follow Node's protocol, not only the Rust code.

use std::io::Write;
use std::process::{Command, Stdio};

use bytes::Bytes;
use hmac::{Hmac, Mac};
use neolab_media_engine::rtmp::handshake::ServerHandshake;
use sha2::Sha256;

const HS: usize = 1536;
const TAIL: [u8; 32] = [
    0xF0, 0xEE, 0xC2, 0x4A, 0x80, 0x68, 0xBE, 0xE8, 0x2E, 0x00, 0xD0, 0xD1, 0x02, 0x9E, 0x7E, 0x57,
    0x6E, 0xEC, 0x5D, 0x2D, 0x29, 0x80, 0x6F, 0xAB, 0x93, 0xB8, 0xE6, 0x36, 0xCF, 0xEB, 0x31, 0xAE,
];

fn hmac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().to_vec()
}

fn offset(b: &[u8], base: usize) -> usize {
    (b[base..base + 4]
        .iter()
        .map(|x| usize::from(*x))
        .sum::<usize>()
        % 728)
        + base
        + 4
}

fn client_key() -> Vec<u8> {
    b"Genuine Adobe Flash Player 001".to_vec()
}
fn server_prefix() -> Vec<u8> {
    b"Genuine Adobe Flash Media Server 001".to_vec()
}
fn server_full() -> Vec<u8> {
    [server_prefix(), TAIL.to_vec()].concat()
}

/// A C1 with a valid digest in the scheme at `base` (772 = A, 8 = B); the other scheme's position holds filler.
fn make_c1(base: usize) -> Vec<u8> {
    let mut c1: Vec<u8> = (0..HS).map(|i| (i * 7 + 3) as u8).collect();
    c1[4..8].copy_from_slice(&[9, 0, 124, 2]); // non-zero version
    let off = offset(&c1, base);
    let d = hmac(&client_key(), &[&c1[..off], &c1[off + 32..]]);
    c1[off..off + 32].copy_from_slice(&d);
    c1
}

/// Checks a digest-handshake reply S0+S1+S2 to `c1`; returns S1's version.
fn check_digest_reply(reply: &[u8], c1: &[u8], base: usize) -> u32 {
    assert_eq!(reply.len(), 1 + 2 * HS);
    assert_eq!(reply[0], 3);
    let (s1, s2) = (&reply[1..1 + HS], &reply[1 + HS..]);
    let off = offset(s1, base);
    assert_eq!(
        &s1[off..off + 32],
        hmac(&server_prefix(), &[&s1[..off], &s1[off + 32..]]).as_slice(),
        "S1 digest"
    );
    let coff = offset(c1, base);
    let key = hmac(&server_full(), &[&c1[coff..coff + 32]]);
    assert_eq!(
        &s2[HS - 32..],
        hmac(&key, &[&s2[..HS - 32]]).as_slice(),
        "S2 digest"
    );
    u32::from_be_bytes([s1[4], s1[5], s1[6], s1[7]])
}

fn rust_reply(c1: &[u8]) -> Vec<u8> {
    let mut hs = ServerHandshake::new();
    let r = hs.push(Bytes::from([&[3u8][..], c1].concat())).unwrap();
    r.reply.expect("reply").to_vec()
}

const NODE_SCRIPT: &str = r#"
const dir = process.argv[1];
const { ServerHandshake } = await import(dir + "/dist/rtmp/handshake.js");
let input = "";
for await (const c of process.stdin) input += c;
const out = JSON.parse(input).map((hex) => {
  const r = new ServerHandshake().push(Buffer.concat([Buffer.from([3]), Buffer.from(hex, "hex")]));
  return r.reply.toString("hex");
});
process.stdout.write(JSON.stringify(out));
"#;

fn node_replies(c1s: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let dir = std::env::var("NODE_ENGINE_DIR").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../neolab-media-engine").to_string()
    });
    let hexes: Vec<String> = c1s
        .iter()
        .map(|c| c.iter().map(|b| format!("{b:02x}")).collect())
        .collect();
    let mut child = Command::new("node")
        .args(["--input-type=module", "-e", NODE_SCRIPT, &dir])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("node");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&hexes).unwrap().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
    v.iter()
        .map(|h| {
            (0..h.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
                .collect()
        })
        .collect()
}

#[test]
fn digest_handshake_scheme_a_and_b_replies_verify() {
    for base in [772usize, 8] {
        let c1 = make_c1(base);
        let reply = rust_reply(&c1);
        let version = check_digest_reply(&reply, &c1, base);
        assert_eq!(version, 0x0405_0001, "scheme at {base}");
    }
}

#[test]
fn the_node_engine_answers_the_same_c1_with_a_reply_that_passes_the_same_checks() {
    let (a, b) = (make_c1(772), make_c1(8));
    let node = node_replies(&[a.clone(), b.clone()]);
    assert_eq!(check_digest_reply(&node[0], &a, 772), 0x0405_0001);
    assert_eq!(check_digest_reply(&node[1], &b, 8), 0x0405_0001);
}

#[test]
fn a_c1_with_a_bad_digest_or_a_zero_version_gets_the_simple_handshake_like_node() {
    let mut bad = make_c1(772);
    let off = offset(&bad, 772);
    bad[off] ^= 1; // digest no longer matches
    let mut zero_version = make_c1(772);
    zero_version[4..8].copy_from_slice(&[0, 0, 0, 0]);
    // C1 with a zero version is simple even if the digest bytes were valid for some scheme.
    let node = node_replies(&[bad.clone(), zero_version.clone()]);
    for (c1, n) in [bad, zero_version].iter().zip(&node) {
        for reply in [rust_reply(c1), n.clone()] {
            assert_eq!(reply.len(), 1 + 2 * HS);
            assert_eq!(reply[0], 3);
            assert_eq!(&reply[5..9], &[0u8; 4], "S1 version bytes stay zero");
            assert_eq!(&reply[1 + HS..], c1.as_slice(), "S2 echoes C1");
        }
    }
}
