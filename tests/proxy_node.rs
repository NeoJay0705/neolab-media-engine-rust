//! RO: `src/rtmp/proxy.rs` and `src/nodenet.rs` against the Node engine (`$NODE_ENGINE_DIR/dist/rtmp/proxy.js`). Node's
//! parser takes its IPv4 / IPv6 judgement from `net.isIPv4` / `net.isIPv6` and the IPv6 text from `net.SocketAddress`
//! (libuv `inet_ntop`), none of which Rust has in that form (rule P2); `test/proxy.test.ts` pins only a handful of values, so
//! the equivalence over the whole input space is checked here against the live module, in ONE node subprocess.
//!
//! Each input is a list of chunks pushed in order to a fresh parser; the per-push outcome sequence must be identical:
//! `["n"]` not done, `["d", address|null, rest as hex]` done, `["e", "<name>: <message>"]` error (Node: the thrown error's
//! name and message, so a non-ProtocolError throw would show; the one known non-ProtocolError throw, `new
//! net.SocketAddress` of a long TCP6 address with a zone id -> `Error: Invalid socket address`, is returned by the Rust
//! port as a ProtocolError with the same message, and is counted separately). Pushing continues after done / error (the parser keeps its
//! buffer in both implementations). Corpus (fixed seed, deterministic): every header of `test/proxy.test.ts` with several
//! chunk splits; an address corpus (v1 TCP4/TCP6 lines, v2 INET/INET6 blocks: leading zeros, uppercase hex, zone ids,
//! IPv4-mapped and IPv4-compatible forms, `::`, full 8-group forms, invalid forms, random token strings); seeded random
//! mutations (byte flips, truncations, insertions, Latin-1 bytes >= 0x80, random splits).

mod helpers;

use std::collections::BTreeMap;

use helpers::node::run_node;
use helpers::proxy::{v1, v2_inet, v2_inet_default, v2_inet6, v2_local, v2_raw, v2_unspec};
use neolab_media_engine::rtmp::proxy::{ProxyParser, ProxyResult};
use serde_json::{Value, json};

const SEED: u64 = 0x4e45_4f4c_5052_4f58;

const NODE_SCRIPT: &str = r#"
const { ProxyParser } = await import(dir + "/dist/rtmp/proxy.js");
const out = input.map((chunks) => {
  const p = new ProxyParser();
  return chunks.map((h) => {
    try {
      const r = p.push(Buffer.from(h, "hex"));
      return r.done ? ["d", r.address, r.rest.toString("hex")] : ["n"];
    } catch (e) {
      return ["e", `${e.name}: ${e.message}`];
    }
  });
});
process.stdout.write(JSON.stringify(out));
"#;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

/// Input: the chunks as hex.
type Case = Vec<String>;

fn case_of(chunks: &[&[u8]]) -> Case {
    chunks.iter().map(|c| hex(c)).collect()
}

/// Splits `data` at the given cut positions (sorted, deduplicated, inside the data).
fn split_at(data: &[u8], cuts: &[usize]) -> Case {
    let mut cuts: Vec<usize> = cuts.iter().copied().filter(|c| *c <= data.len()).collect();
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::new();
    let mut at = 0;
    for c in cuts {
        out.push(hex(&data[at..c]));
        at = c;
    }
    out.push(hex(&data[at..]));
    out
}

fn random_split(rng: &mut Rng, data: &[u8]) -> Case {
    let k = rng.below(5);
    let cuts: Vec<usize> = (0..k).map(|_| rng.below(data.len() + 1)).collect();
    split_at(data, &cuts)
}

/// A few chunkings of one byte string: whole, byte by byte, every single cut, and two random splits.
fn splits(rng: &mut Rng, data: &[u8], out: &mut Vec<Case>) {
    out.push(case_of(&[data]));
    out.push(data.iter().map(|b| hex(&[*b])).collect());
    for cut in 1..data.len() {
        out.push(split_at(data, &[cut]));
    }
    out.push(random_split(rng, data));
    out.push(random_split(rng, data));
}

const REST: &[u8] = b"RTMP-after-header";

/// Every header used in `test/proxy.test.ts`.
fn test_headers() -> Vec<Vec<u8>> {
    let cat = |a: &[u8], b: &[u8]| [a, b].concat();
    let base = "PROXY UNKNOWN ";
    let line107 = format!("{base}{}", "x".repeat(107 - 2 - base.len()));
    let mut h = vec![
        cat(&v1("PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935"), REST),
        v1("PROXY TCP6 2001:0DB8:0:0:0:0:0:1 ::1 5 6"),
        v1("PROXY TCP6 ::ffff:1.2.3.4 ::1 5 6"),
        cat(&v1("PROXY UNKNOWN"), REST),
        v1("PROXY UNKNOWN 1.2.3.4 5.6.7.8 1 2 anything"),
        cat(&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2"), REST),
        v1(&line107),
        v1(&format!("{line107}x")),
        format!("{base}{}", "x".repeat(200)).into_bytes(),
        b"PROXY TCP4 1.2.3.4 5.6.7.8 1 2\n".to_vec(),
        v1("PROXY UDP4 1.2.3.4 5.6.7.8 1 2"),
        v1("PROXY TCP4 1.2.3 5.6.7.8 1 2"),
        v1("PROXY TCP4 ::1 5.6.7.8 1 2"),
        v1("PROXY TCP6 1.2.3.4 ::1 1 2"),
        v1("PROXY TCP4 1.2.3.4 5.6.7.8 65536 2"),
        v1("PROXY TCP4 1.2.3.4 5.6.7.8 x 2"),
        v1("PROXY TCP4 1.2.3.4 5.6.7.8 1"),
        v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2 3"),
        b"GET / HTTP/1.1\r\n".to_vec(),
        b"PROXX ".to_vec(),
        vec![0x03],
        cat(&v2_inet_default("198.51.100.9"), REST),
        cat(&v2_inet6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42]), REST),
        v2_inet6([0, 0, 0, 0, 0, 0xffff, 0x0102, 0x0304]),
        cat(&v2_local(true), REST),
        cat(&v2_unspec(), REST),
        v2_local(false),
        cat(&v2_raw(0x21, 0x31, &[0u8; 216], None), REST),
        v2_raw(0x11, 0x11, &[0u8; 12], None),
        v2_raw(0x22, 0x11, &[0u8; 12], None),
        v2_raw(0x21, 0x41, &[0u8; 12], None),
        v2_raw(0x21, 0x13, &[0u8; 12], None),
        v2_raw(0x21, 0x11, &[0u8; 11], None),
        v2_raw(0x21, 0x21, &[0u8; 35], None),
        v2_raw(0x21, 0x31, &[0u8; 215], None),
        v2_raw(0x21, 0x11, &[], Some(4097)),
        v2_raw(0x21, 0x11, &vec![0u8; 4096], None),
        v2_raw(0x21, 0x11, &vec![0u8; 4000], Some(4096)),
        vec![0x0d, 0x0a, 0x0d, 0x0b],
        v2_inet("198.51.100.9", "10.0.0.1", 4000, 1935, false),
    ];
    // the truncated prefixes of the first and second signature forms
    h.push(b"PROXY".to_vec());
    h.push(b"PROXY ".to_vec());
    h.push(Vec::new());
    h
}

const V4_ADDRS: &[&str] = &[
    "1.2.3.4",
    "0.0.0.0",
    "255.255.255.255",
    "10.0.0.1",
    "203.0.113.7",
    "256.1.1.1",
    "1.2.3",
    "1.2.3.4.5",
    "01.2.3.4",
    "1.2.3.04",
    "00.0.0.0",
    "1.2.3.",
    ".1.2.3",
    "1..3.4",
    "1.2.3.4 ",
    "a.b.c.d",
    "1.2.3.-4",
    "999.1.1.1",
    "1.2.3.250",
    "127.0.0.1",
    "1.1.1.1",
    "192.168.001.1",
    "٣.1.1.1",
];

const V6_ADDRS: &[&str] = &[
    "::",
    "::1",
    "1::",
    "::0",
    "0::0",
    "0:0:0:0:0:0:0:0",
    "0:0:0:0:0:0:0:1",
    "1:2:3:4:5:6:7:8",
    "1:2:3:4:5:6:7::",
    "::2:3:4:5:6:7:8",
    "1::3:4:5:6:7:8",
    "1:2:3:4:5:6:7:8:9",
    "1:2:3:4:5:6:7",
    "1:2:3:4:5:6::",
    "::2:3:4:5:6:7",
    "2001:0DB8:0:0:0:0:0:1",
    "2001:DB8::1",
    "2001:db8:0:0:1:0:0:1",
    "2001:db8:0:0:0:1:0:0",
    "2001:0db8:0000:0000:0000:0000:0000:0001",
    "00000::1",
    "0000:0000:0000:0000:0000:0000:0000:0001",
    "00001::1",
    "fe80::1",
    "fe80::1%lo",
    "fe80::1%eth0",
    "fe80::1%",
    "fe80::1%1",
    "fe80::1%a%b",
    "fe80::1%a-b.c:d",
    "fe80::1%_",
    "fe80::1% ",
    "::1%lo",
    "FE80::ABCD%LO",
    "::ffff:1.2.3.4",
    "::FFFF:1.2.3.4",
    "::ffff:0.0.0.0",
    "::ffff:0:0",
    "::ffff:255.255.255.255",
    "::ffff:0102:0304",
    "::0102:0304",
    "::1.2.3.4",
    "::0.0.0.1",
    "::0.0.0.0",
    "::1.0.0.0",
    "0:0:0:0:0:0:1.2.3.4",
    "0:0:0:0:0:ffff:1.2.3.4",
    "0:0:0:0:0:ffff:0:0",
    "0:0:0:0:0:1:1.2.3.4",
    "0:0:0:0:ffff:0:1.2.3.4",
    "1::1.2.3.4",
    "1:2:3:4:5:6:1.2.3.4",
    "1:2:3:4:5::1.2.3.4",
    "1:2:3:4:5:6::1.2.3.4",
    "1:2:3:4:5:6:7:1.2.3.4",
    "::1.2.3",
    "::1.2.3.4.5",
    "::1.2.3.04",
    "1.2.3.4::",
    "1.2.3.4",
    "::ffff:1.2.3.4%lo",
    "64:ff9b::192.0.2.33",
    "::ffff:ffff",
    "::ffff:1",
    ":::",
    ":1",
    "1:",
    "1::2::3",
    "::1::",
    "g::1",
    "::12345",
    "1:2:3:4:5:6:7:8%lo",
    "0000:0000:0000:0000:0000:ffff:255.255.255.255%lo",
    "0000:0000:0000:0000:0000:ffff:25.25.25.25%lo",
    "0000:0000:0000:0000:0000:0000:255.255.255.255",
    "0000:0000:0000:0000:0000:0000:255.255.255.25%lo",
    "0000:0000:0000:0000:0000:0000:1.2.3.4%lo",
    "0000:0000:0000:0000:0000:0000:1.2.3.4%",
    "0000:0000:0000:0000:ffff:0000:1.2.3.4%lo",
    "0:0:1:0:0:1:0:0",
    "1:0:0:2:0:0:0:3",
    "1:0:0:0:2:0:0:3",
    "1:0:0:2:0:0:3:4",
    "0:1:0:1:0:1:0:1",
    "0:0:0:1:0:0:0:0",
    "0:0:0:0:1:0:0:0",
    "::0:0:0:0:0:1",
    "::ffff:0:1",
    "0:0:0:0:0:ffff::",
    "::ffff:",
    "::f",
    "f::",
    "F::F",
    " ::1",
    "::1 ",
    "[::1]",
    "::1/64",
    "",
    "::0000:0000:0000:0000:0000:0001",
    "0:0:0:0:0:0:0:0%lo",
    "1:2:3:4:5:6:7:8%",
    "::%lo",
    "%lo",
    "::%",
    "ffff::ffff:ffff:ffff:ffff:ffff:ffff",
    "::0001:2:3:4:5:6",
    "0:0:0:0:0:0:0.0.0.1",
    "0:0:0:0:0:0:0.0.0.0",
    "0:0:0:0:0:0:ffff:ffff",
];

/// Pieces for random IPv6-like strings.
const V6_TOKENS: &[&str] = &[
    "0", "1", "ffff", "FFFF", "::", ":", ":", ".", "%", "lo", "1.2.3.4", "0.0.0.1", "256", "00000",
    "g", "abcd", "0000", "2001", "db8", "ffff:", "::ffff:", "1.2.3", "-", "eth0", "a", "0:0",
    "0:0:0",
];

const V4_TOKENS: &[&str] = &[
    "0", "1", "2", "9", "10", "25", "255", "256", "300", "00", "01", ".", ".", ".", "-", "a", " ",
    "1.2.3.4",
];

fn tokens(rng: &mut Rng, pool: &[&str]) -> String {
    let n = 1 + rng.below(9);
    (0..n).map(|_| *rng.pick(pool)).collect()
}

/// Address corpus: v1 TCP4 / TCP6 lines and v2 INET / INET6 blocks.
fn address_corpus(rng: &mut Rng, out: &mut Vec<Case>) {
    let mut lines: Vec<String> = Vec::new();
    let v4: Vec<String> = V4_ADDRS
        .iter()
        .map(|s| s.to_string())
        .chain((0..300).map(|_| tokens(rng, V4_TOKENS)))
        .collect();
    let v6: Vec<String> = V6_ADDRS
        .iter()
        .map(|s| s.to_string())
        .chain((0..4000).map(|_| tokens(rng, V6_TOKENS)))
        .collect();
    for a in &v4 {
        lines.push(format!("PROXY TCP4 {a} 10.0.0.1 1 2"));
        lines.push(format!("PROXY TCP4 1.2.3.4 {a} 1 2"));
    }
    for a in &v6 {
        lines.push(format!("PROXY TCP6 {a} ::1 5 6"));
        lines.push(format!("PROXY TCP6 ::1 {a} 5 6"));
    }
    // ports
    for p in [
        "0", "65535", "65536", "00001", "123456", "", "-1", "1e3", "٣", "99999", "+1", " 1",
    ] {
        lines.push(format!("PROXY TCP4 1.2.3.4 5.6.7.8 {p} 2"));
        lines.push(format!("PROXY TCP6 ::1 ::2 1 {p}"));
    }
    for l in &lines {
        let mut data = v1(l);
        // latin1: chars above 0xff cannot be bytes; the corpus entries only hold <= 0xff except the digit above
        if l.chars().any(|c| c as u32 > 0xff) {
            data = l.chars().map(|c| c as u32 as u8).chain(*b"\r\n").collect();
        }
        out.push(case_of(&[&data]));
        if rng.below(4) == 0 {
            out.push(random_split(rng, &data));
        }
    }
    // v2 INET: every address pattern in the first and second field
    for a in [
        "0.0.0.0",
        "1.2.3.4",
        "255.255.255.255",
        "10.0.0.1",
        "198.51.100.9",
        "127.0.0.1",
    ] {
        let data = v2_inet(a, "10.0.0.1", 4000, 1935, rng.below(2) == 0);
        splits(rng, &data, out);
    }
    // v2 INET6: groups from a small set that exercises every compression rule, plus random groups
    let pool: [u16; 8] = [0, 0, 0, 1, 0xffff, 0x0102, 0x1234, 0xabcd];
    for _ in 0..6000 {
        let g: [u16; 8] = std::array::from_fn(|i| {
            if rng.below(3) == 0 {
                rng.next() as u16
            } else if i < 5 && rng.below(2) == 0 {
                0
            } else {
                *rng.pick(&pool)
            }
        });
        out.push(case_of(&[&v2_inet6(g)]));
    }
    for g in [
        [0u16; 8],
        [0, 0, 0, 0, 0, 0, 0, 1],
        [1, 0, 0, 0, 0, 0, 0, 0],
        [0, 0, 0, 0, 0, 0, 0x0102, 0x0304],
        [0, 0, 0, 0, 0, 0xffff, 0x0102, 0x0304],
        [0, 0, 0, 0, 0, 0xffff, 0, 0],
        [0, 0, 0, 0, 0, 0, 0, 0x0001],
        [0, 0, 0, 0, 0, 0, 1, 0],
        [0, 0, 0, 0, 0, 1, 0x0102, 0x0304],
        [0, 0, 0, 0, 0xffff, 0, 0x0102, 0x0304],
        [1, 2, 3, 4, 5, 6, 7, 8],
        [0x2001, 0xdb8, 0, 0, 1, 0, 0, 1],
        [0x2001, 0xdb8, 0, 0, 0, 1, 0, 0],
        [0xfe80, 0, 0, 0, 0, 0, 0, 1],
    ] {
        splits(rng, &v2_inet6(g), out);
    }
}

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut d = base.to_vec();
    for _ in 0..1 + rng.below(3) {
        match rng.below(7) {
            0 if !d.is_empty() => {
                let i = rng.below(d.len());
                d[i] ^= 1 << rng.below(8); // bit flip
            }
            1 if !d.is_empty() => {
                let i = rng.below(d.len());
                d[i] = rng.next() as u8; // random byte
            }
            2 if !d.is_empty() => {
                let i = rng.below(d.len());
                d[i] = 0x80 + rng.below(128) as u8; // Latin-1 byte >= 0x80
            }
            3 => {
                let i = rng.below(d.len() + 1);
                let b = *rng.pick(&[0x0d, 0x0a, b' ', 0x00, b':', b'.', b'%', 0xff, 0xe9, b'0']);
                d.insert(i, b);
            }
            4 => {
                let i = rng.below(d.len() + 1);
                let n = 1 + rng.below(8);
                let ins: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                d.splice(i..i, ins);
            }
            5 => {
                let n = rng.below(d.len() + 1);
                d.truncate(n); // truncation
            }
            _ if d.len() > 1 => {
                let i = rng.below(d.len());
                d.remove(i);
            }
            _ => {}
        }
    }
    d
}

fn mutation_corpus(rng: &mut Rng, bases: &[Vec<u8>], n: usize, out: &mut Vec<Case>) {
    for _ in 0..n {
        let base = rng.pick(bases).clone();
        let d = mutate(rng, &base);
        out.push(random_split(rng, &d));
    }
}

/// Rust side of one case, in the form the Node script writes.
fn run_rust(case: &Case) -> Value {
    let mut p = ProxyParser::new();
    Value::Array(
        case.iter()
            .map(|h| match p.push(&unhex(h)) {
                Ok(ProxyResult::NotDone) => json!(["n"]),
                Ok(ProxyResult::Done { address, rest }) => json!(["d", address, hex(&rest)]),
                Err(e) => json!(["e", format!("ProtocolError: {}", e.message)]),
            })
            .collect(),
    )
}

#[test]
fn proxy_parser_matches_node_on_the_corpus() {
    let mut rng = Rng(SEED);
    let mut cases: Vec<Case> = Vec::new();
    let headers = test_headers();
    for h in &headers {
        splits(&mut rng, h, &mut cases);
    }
    let n_headers = cases.len();
    address_corpus(&mut rng, &mut cases);
    let n_address = cases.len() - n_headers;
    // mutation bases: the test headers and some address lines / blocks
    let mut bases = headers.clone();
    for a in ["::ffff:1.2.3.4", "2001:db8::1", "fe80::1%lo", "::1.2.3.4"] {
        bases.push(v1(&format!("PROXY TCP6 {a} ::1 1935 80")));
    }
    bases.push(v1("PROXY TCP4 192.0.2.1 192.0.2.2 1 2"));
    bases.push(v2_inet6([0x2001, 0xdb8, 0, 0, 1, 0, 0, 1]));
    bases.push(v2_inet("1.2.3.4", "5.6.7.8", 1, 2, true));
    mutation_corpus(&mut rng, &bases, 20_000, &mut cases);
    let n_mut = cases.len() - n_headers - n_address;
    let total = cases.len();
    assert!(total >= 20_000);

    let node = run_node(NODE_SCRIPT, &json!(cases));
    let mut node: Vec<Value> = node.as_array().expect("node output is an array").clone();
    assert_eq!(node.len(), total);
    // Node: `Error: Invalid socket address` (ERR_INVALID_ADDRESS from `net.SocketAddress`) is not a ProtocolError
    let mut invalid_socket_address = 0;
    for case in &mut node {
        for o in case.as_array_mut().unwrap() {
            if o[1] == json!("Error: Invalid socket address") {
                o[1] = json!("ProtocolError: Invalid socket address");
                invalid_socket_address += 1;
            }
        }
    }

    let mut pushes: BTreeMap<&str, usize> = BTreeMap::new();
    let mut last: BTreeMap<&str, usize> = BTreeMap::new();
    let mut messages: BTreeMap<String, usize> = BTreeMap::new();
    let (mut addr_some, mut addr_null, mut v6_text) = (0, 0, 0);
    let mut mismatches: Vec<String> = Vec::new();
    let mut n_mismatch = 0;
    for (case, nv) in cases.iter().zip(&node) {
        let rv = run_rust(case);
        for o in rv.as_array().unwrap() {
            let k = match o[0].as_str().unwrap() {
                "n" => "not-done",
                "d" => "done",
                _ => "error",
            };
            *pushes.entry(k).or_default() += 1;
            if k == "done" {
                match o[1].as_str() {
                    Some(a) => {
                        addr_some += 1;
                        if a.contains(':') {
                            v6_text += 1;
                        }
                    }
                    None => addr_null += 1,
                }
            }
            if k == "error" {
                *messages
                    .entry(o[1].as_str().unwrap().to_string())
                    .or_default() += 1;
            }
        }
        let k = match rv
            .as_array()
            .unwrap()
            .last()
            .map(|o| o[0].as_str().unwrap())
        {
            Some("n") => "not-done",
            Some("d") => "done",
            Some(_) => "error",
            None => "empty",
        };
        *last.entry(k).or_default() += 1;
        if &rv != nv {
            n_mismatch += 1;
            if mismatches.len() < 10 {
                mismatches.push(format!("chunks {case:?}\n  rust {rv}\n  node {nv}"));
            }
        }
    }
    println!("seed {SEED:#x}");
    println!(
        "inputs: total {total} (test headers {n_headers}, addresses {n_address}, mutations {n_mut})"
    );
    println!("push outcomes: {pushes:?}");
    println!("final outcome per input: {last:?}");
    println!("done: address {addr_some} (IPv6 text {v6_text}), null {addr_null}");
    for (m, c) in &messages {
        println!("error {c:>7} x {m}");
    }
    println!(
        "Node `Error: Invalid socket address` (non-ProtocolError throws): {invalid_socket_address}"
    );
    println!("mismatches: {n_mismatch}");
    assert!(
        n_mismatch == 0,
        "{n_mismatch} mismatches, first:\n{}",
        mismatches.join("\n")
    );
}
