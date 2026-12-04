//! RO (R-02): the request head parser of `src/http/h1.rs` keeps its buffer bounded and parses in bounded time for heads that
//! are never completed, and behaves as Node's `http` module (timeouts shortened on both servers, see `helpers/nodehttp.rs`).
//!
//! Measured on Node 22.23 (`http.createServer`, the engine's server has the same defaults): llhttp skips CR / LF before the
//! request line and the blanks after the method, after the URL and after the `:` of a header without limit and without
//! counting them toward `maxHeaderSize`: no `400` / `431`, the connection stays open and is answered `408 Request Timeout`
//! (`Connection: close`) and closed by the first connection check after `headersTimeout` (a connection that was never
//! served counts from its creation; llhttp starts no message for CR / LF, so a served connection that only receives a
//! lone `LF` now and then has no timer but the keep-alive idle timeout, and every `LF` restarts that one: it stays open as long
//! as the `LF`s come within `keepAliveTimeout + 1000 ms`).

mod helpers;

use std::time::{Duration, Instant};

use helpers::in_local;
use helpers::nodehttp::{Client, NodeHttp, RustHttp};
use neolab_media_engine::http::h1::H1Options;

fn opts() -> H1Options {
    H1Options {
        keep_alive_ms: 300,
        headers_timeout_ms: 5000,
        request_timeout_ms: 10_000,
        check_interval_ms: 500,
    }
}

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("VmRSS")
}

const MIB: usize = 1 << 20;

struct Flood {
    name: &'static str,
    prefix: &'static [u8],
    filler: &'static [u8],
    total: usize,
}

const FLOODS: [Flood; 4] = [
    Flood {
        name: "32 MiB of CRLF",
        prefix: b"",
        filler: b"\r\n",
        total: 32 * MIB,
    },
    Flood {
        name: "GET + 8 MiB of spaces",
        prefix: b"GET ",
        filler: b" ",
        total: 8 * MIB,
    },
    Flood {
        name: "GET / + 8 MiB of spaces",
        prefix: b"GET / ",
        filler: b" ",
        total: 8 * MIB,
    },
    Flood {
        name: "a header + 8 MiB of blanks",
        prefix: b"GET / HTTP/1.1\r\nA:",
        filler: b" ",
        total: 8 * MIB,
    },
];

struct Outcome {
    name: &'static str,
    /// What the server sent.
    raw: String,
    /// Time from the connection until the server closed it.
    closed_after: Option<Duration>,
    /// Time the flood took to be accepted; `None` when the server closed before it was all sent.
    flood_took: Option<Duration>,
    rss_growth_kb: u64,
}

/// Sends the floods one after the other (each on its own connection, left open), then waits for the server to close them.
async fn run_floods(port: u16) -> Vec<Outcome> {
    let mut open = Vec::new();
    for f in &FLOODS {
        let rss0 = rss_kb();
        let mut c = Client::open(port).await;
        let t0 = Instant::now();
        let ok = c.send(f.prefix).await && c.flood(f.filler, f.total).await;
        let took = t0.elapsed();
        open.push((f, c, ok.then_some(took), rss_kb().saturating_sub(rss0)));
    }
    let mut out = Vec::new();
    for (f, c, flood_took, rss_growth_kb) in open {
        let closed_after = c.wait_closed(Duration::from_secs(20)).await;
        out.push(Outcome {
            name: f.name,
            raw: c.text(),
            closed_after,
            flood_took,
            rss_growth_kb,
        });
    }
    out
}

#[tokio::test]
async fn floods_of_blanks_are_bounded_and_answered_like_node() {
    in_local(async {
        let node = NodeHttp::start(&opts());
        let node_out = run_floods(node.port).await;
        let rust = RustHttp::start(opts()).await;
        let rust_out = run_floods(rust.port).await;
        let mut problems = Vec::new();
        for (n, r) in node_out.iter().zip(&rust_out) {
            println!(
                "{:28} node: {:?} closed after {:?}, flood {:?}, rss +{} kB | rust: {:?} closed after {:?}, flood {:?}, rss +{} kB",
                n.name, n.raw, n.closed_after, n.flood_took, n.rss_growth_kb,
                r.raw, r.closed_after, r.flood_took, r.rss_growth_kb
            );
            if n.raw != "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n" {
                problems.push(format!("{}: node answered {:?}", n.name, n.raw));
            }
            if r.raw != n.raw {
                problems.push(format!("{}: node {:?}, rust {:?}", n.name, n.raw, r.raw));
            }
            match (n.closed_after, r.closed_after) {
                (Some(a), Some(b)) => {
                    if a.abs_diff(b) > Duration::from_millis(700) {
                        problems.push(format!("{}: closed after node {a:?}, rust {b:?}", n.name));
                    }
                }
                other => problems.push(format!("{}: not closed: {other:?}", n.name)),
            }
            // The whole flood is accepted (no 431 / 400 for blanks) and fast: the buffer does not grow, nothing is parsed twice.
            match r.flood_took {
                None => problems.push(format!("{}: rust closed the connection during the flood", n.name)),
                Some(t) if t > Duration::from_millis(2500) => {
                    problems.push(format!("{}: rust took {t:?} to accept the flood", n.name));
                }
                _ => {}
            }
            if r.rss_growth_kb > 12 * 1024 {
                problems.push(format!(
                    "{}: rust rss grew by {} kB (the buffer is not bounded)",
                    n.name, r.rss_growth_kb
                ));
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    })
    .await;
}

/// A served keep-alive connection that receives a lone LF now and then: Node has no timer for it but the keep-alive idle
/// timeout (`keepAliveTimeout` 300 ms + 1000 ms), which every LF restarts. Rust does the same, and closes it that long
/// after the last LF.
#[tokio::test]
async fn lone_line_feeds_on_a_served_connection_behave_like_node() {
    in_local(async {
        async fn run(port: u16) -> (Vec<String>, bool, Duration) {
            let mut c = Client::open(port).await;
            assert!(c.send(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await);
            let end = Instant::now() + Duration::from_secs(5);
            while c.status_lines().is_empty() {
                assert!(Instant::now() < end, "no response");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // longer than keep-alive (1300 ms) and longer than the headers timeout (5 s: no message was started)
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(150)).await;
                assert!(c.send(b"\n").await);
            }
            let open_after_lfs = !c.is_closed();
            let last = Instant::now();
            let closed = c.wait_closed(Duration::from_secs(5)).await.expect("closed");
            let after_last = c.opened + closed - last;
            (c.status_lines(), open_after_lfs, after_last)
        }
        let node = NodeHttp::start(&opts());
        let (nl, n_open, n_after) = run(node.port).await;
        let rust = RustHttp::start(opts()).await;
        let (rl, r_open, r_after) = run(rust.port).await;
        println!("node: {nl:?} open {n_open} closed {n_after:?} after the last LF; rust: {rl:?} open {r_open} closed {r_after:?}");
        assert_eq!(nl, ["HTTP/1.1 200 OK"]);
        assert_eq!(rl, nl);
        assert!(n_open && r_open, "kept open by the LFs: node {n_open}, rust {r_open}");
        assert!(
            r_after > Duration::from_millis(900) && r_after < Duration::from_millis(1800),
            "{r_after:?}"
        );
        assert!(n_after.abs_diff(r_after) < Duration::from_millis(400), "node {n_after:?}, rust {r_after:?}");
    })
    .await;
}
