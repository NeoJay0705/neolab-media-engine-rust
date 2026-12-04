//! RO + RT for `src/nodenet.rs`: `net.isIPv4` / `net.isIPv6` / the `net.SocketAddress` IPv6 text against live Node (one
//! node subprocess, seeded random corpus), and `peer_address` (`socket.remoteAddress`) values.

mod helpers;

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};

use helpers::node::run_node;
use neolab_media_engine::nodenet::{is_ipv4, is_ipv6, peer_address, socket_address_ipv6};
use serde_json::json;

const SEED: u64 = 0x4e45_4f4c_4e45_5400;

const NODE_SCRIPT: &str = r#"
const net = await import("node:net");
const out = input.map((s) => {
  let a = null;
  try { a = new net.SocketAddress({ address: s, family: "ipv6" }).address; } catch { a = null; }
  return [net.isIPv4(s), net.isIPv6(s), a];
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
}

/// A (mostly valid) IPv6 text: random groups, random zero runs, random compression, case, leading zeros, v4 tail, zone.
fn structured(rng: &mut Rng) -> String {
    let pool = [0u16, 0, 0, 1, 0xffff, 0x102, 0xabcd, 0x1234];
    let mut g: Vec<u16> = (0..8)
        .map(|_| {
            if rng.below(4) == 0 {
                rng.next() as u16
            } else {
                pool[rng.below(pool.len())]
            }
        })
        .collect();
    if rng.below(3) == 0 {
        for x in g.iter_mut().take(1 + rng.below(7)) {
            *x = 0;
        }
    }
    if rng.below(5) == 0 {
        g[5] = 0xffff;
        for x in g.iter_mut().take(5) {
            *x = 0;
        }
    }
    let fmt = |v: u16, rng: &mut Rng| match rng.below(3) {
        0 => format!("{v:04x}"),
        1 => format!("{v:X}"),
        _ => format!("{v:x}"),
    };
    let v4_tail = rng.below(3) == 0;
    let n = if v4_tail { 6 } else { 8 };
    let mut items: Vec<String> = g[..n].iter().map(|v| fmt(*v, rng)).collect();
    if v4_tail {
        items.push(format!(
            "{}.{}.{}.{}",
            g[6] >> 8,
            g[6] & 255,
            g[7] >> 8,
            g[7] & 255
        ));
    }
    let mut s = items.join(":");
    // compress a random run
    if rng.below(2) == 0 {
        let a = rng.below(items.len());
        let b = a + rng.below(items.len() - a + 1);
        let head = items[..a].join(":");
        let tail = items[b..].join(":");
        s = format!("{head}::{tail}");
    }
    match rng.below(6) {
        0 => s.push_str("%lo"),
        1 => s.push_str("%eth0"),
        2 => s.push('%'),
        _ => {}
    }
    s
}

fn noisy(rng: &mut Rng, base: &str) -> String {
    let mut b: Vec<char> = base.chars().collect();
    let junk = ['0', ':', '.', '%', 'g', 'f', '1', ' ', '-', '\u{e9}'];
    for _ in 0..rng.below(3) {
        let i = rng.below(b.len() + 1);
        match rng.below(3) {
            0 => b.insert(i, junk[rng.below(junk.len())]),
            1 if i < b.len() => {
                b.remove(i);
            }
            _ if i < b.len() => b[i] = junk[rng.below(junk.len())],
            _ => {}
        }
    }
    b.into_iter().collect()
}

/// `is_ipv4`, `is_ipv6` and the `SocketAddress` text agree with Node on a seeded corpus.
#[test]
fn is_ip_and_ipv6_text_match_node() {
    let mut rng = Rng(SEED);
    let mut inputs: Vec<String> = Vec::new();
    for _ in 0..15_000 {
        inputs.push(structured(&mut rng));
    }
    for _ in 0..15_000 {
        let base = structured(&mut rng);
        inputs.push(noisy(&mut rng, &base));
    }
    for _ in 0..3_000 {
        let v4 = format!(
            "{}.{}.{}.{}",
            rng.below(300),
            rng.below(300),
            rng.below(10),
            rng.below(256)
        );
        inputs.push(noisy(&mut rng, &v4));
        inputs.push(v4);
    }
    for s in [
        "",
        "::",
        "::1",
        "1.2.3.4",
        "::ffff:1.2.3.4",
        "::1.2.3.4",
        "::0102:0304",
        "fe80::1%eth0",
        "fe80::1%",
        "01.2.3.4",
    ] {
        inputs.push(s.to_string());
    }
    let node = run_node(NODE_SCRIPT, &json!(inputs));
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), inputs.len());
    let (mut v6_valid, mut bad) = (0, Vec::new());
    for (s, n) in inputs.iter().zip(node) {
        let want = (
            n[0].as_bool().unwrap(),
            n[1].as_bool().unwrap(),
            n[2].as_str().map(str::to_string),
        );
        let got = (is_ipv4(s), is_ipv6(s), socket_address_ipv6(s));
        if want.1 {
            v6_valid += 1;
        }
        if got != want && bad.len() < 10 {
            bad.push(format!("{s:?}: rust {got:?}, node {want:?}"));
        }
        if got != want {
            bad.push(String::new());
        }
    }
    println!("inputs {} (valid IPv6: {v6_valid})", inputs.len());
    assert!(bad.is_empty(), "mismatches:\n{}", bad.join("\n"));
}

fn lo_index() -> u32 {
    // SAFETY: a NUL-terminated name.
    unsafe { libc::if_nametoindex(c"lo".as_ptr()) }
}

fn v6(text: &str, scope: u32) -> SocketAddr {
    SocketAddr::V6(SocketAddrV6::new(
        text.parse::<Ipv6Addr>().unwrap(),
        1935,
        0,
        scope,
    ))
}

/// `socket.remoteAddress` of accepted sockets. Each expected value was confirmed with Node 22.23.4 (libuv 1.51.0):
/// - IPv4: dotted decimal (`server.listen(0, "127.0.0.1")`, `socket.remoteAddress` = `127.0.0.1`).
/// - `::1`: server `net.createServer().listen(0, "::")`, a client connecting to `::1` sees `::1`.
/// - `::ffff:127.0.0.1`: the same server, a client of `127.0.0.1` sees `::ffff:127.0.0.1`.
/// - `::1.2.3.4`: `new net.SocketAddress({address: "::0102:0304", family: "ipv6"}).address` = `::1.2.3.4` (the same libuv
///   `inet_ntop` text as `remoteAddress`; Rust's `Ipv6Addr` Display gives `::102:304`).
/// - `2001:db8:0:0:1:0:0:1`: the same call gives `2001:db8::1:0:0:1` (the first of two equal zero runs is compressed).
/// - `fe80::1` with scope id of `lo`: run live: a client connecting to a link-local address `fe80::…%<ifname>` made the
///   server see `socket.remoteAddress` = `fe80::…%<ifname>`, i.e. `<text>%<interface name>`.
#[test]
fn peer_address_forms() {
    assert_eq!(
        peer_address(&SocketAddr::from((Ipv4Addr::new(10, 1, 2, 3), 1935))),
        "10.1.2.3"
    );
    assert_eq!(peer_address(&v6("::1", 0)), "::1");
    assert_eq!(peer_address(&v6("::ffff:127.0.0.1", 0)), "::ffff:127.0.0.1");
    assert_eq!(peer_address(&v6("::1.2.3.4", 0)), "::1.2.3.4");
    assert_eq!(peer_address(&v6("::102:304", 0)), "::1.2.3.4");
    assert_eq!(
        peer_address(&v6("2001:db8:0:0:1:0:0:1", 0)),
        "2001:db8::1:0:0:1"
    );
    let lo = lo_index();
    assert_ne!(lo, 0, "interface lo exists");
    assert_eq!(peer_address(&v6("fe80::1", lo)), "fe80::1%lo");
}
