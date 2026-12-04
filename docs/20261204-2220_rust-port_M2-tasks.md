# rust-port — M2 tasks

Status: CONFIRMED by the user on 2026-12-04 (reviewed with the addendum, review-agent-fable round 1, objective 5).

Design: `docs/20261204-2135_rust-port_M2-design.md` (sections cited as "addendum §n"). Shared design, traceability and M1 rules as in `docs/20261204-1255_rust-port_M1-tasks.md`.
Order is a strict chain: a task starts only after the previous one passed acceptance. No Node-repository change. Each task is one commit after the pre-commit security check; nothing is pushed.

Standing acceptance for every task: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` clean, including all earlier tests. RT files keep the Node case names; the task report lists each translated case with its Node line.

| # | Task | Acceptance (evidence checked by the main agent) |
|---|---|---|
| M2-T1 | `nodenet` (Node `net.isIPv4` / `isIPv6`, `SocketAddress` IPv6 text, peer `remoteAddress` with `%<ifname>`); `rtmp::proxy` (`ProxyParser`); peer address of the RTMP listeners through `nodenet` | RT proxy (15 cases); parser parity with the live Node parser on the test headers, seeded mutations and an address corpus (seed and counts reported); peer-address test |
| M2-T2 | `rtmp::server` PROXY path (direct `TcpStream` read, 64 KiB reads, timer cleared on every exit), one prefixed stream for RTMPS, `close()` with sockets in header read / handshake and their logs (addendum §3); remove the N6 proxy rejections and change the tests listed in addendum §4; test helpers for PROXY and the RTMPS prefix | RT rtmp-proxy (25 cases), 5× stable; header timer cases in `tests/handshake_timers.rs`; `cargo test --release --test main_proxy` (addendum §4) |
| M2-T3 | `reload` (`load_config`, D7 → D6 → D8 → D9 → D10, `TLS replacement failed` mapping), Node `Config` JSON shape, SIGHUP wiring; remove `tests/main_sighup.rs` | `ignoredKeys` parity with the live Node module (corpus of addendum §4); RT reload (18 cases), 5× stable; `ENGINE_BIN=<release binary> npx vitest run test/p7-reload.test.ts` 3× pass |
| M2-T4 | Review by review-agent-neon (implementation vs requirements and the addendum), fixes, regression | Findings resolved or decided; M2-T1–T3 acceptance re-run; `cargo test`; the M1 BB set (9 files + 2 `recording-process` cases) and the differential suite (10 scenarios) with the release binary |

## Progress

| Task | Result | Commit |
|---|---|---|
| M2-T1 | Accepted: 15 proxy cases translated; parser parity with Node 48,464 inputs (seed `0x4e454f4c50524f58`), 0 mismatches; `nodenet` forms equal to Node on 36,010 strings; peer address with `%<ifname>` also used by the control/metadata listener (`remoteAddress` of the metadata hub). A Node `SocketAddress` throw (`Invalid socket address`) leaves the Node parser as a plain `Error`; Rust returns a `ProtocolError` with the same message (only the message is observable) | `d3721fa` |
| M2-T2 | Accepted: 25 rtmp-proxy cases, 5× stable; header timer and close-log cases in `handshake_timers`; `main_proxy` (release) incl. SIGTERM exit 0 with sockets in header read / handshake; mutation checks fail as expected. Close-time debug lines are equal to Node's but written before `close()` resolves (Node: just after); runtime event order, not required by S3 | `d0dd2b1` |
| M2-T3 | Accepted: 18 reload cases, 5× stable; `ignoredKeys` / Config-shape parity with Node: 349 configs, 23,849 leaf values over 79 paths, 2,100 pairs, 0 mismatches (seed `0x4e454f4c52454c4f`); BB p7-reload passes 3× with the release binary (wrapper log shows the Rust binary) and once more in the main agent's run; `main_sighup.rs` removed | `6e694b5` |
| M2-T4 | Accepted: review-agent-neon found 4. R2-01 fixed (a DER certificate now fails the TLS context like Node's OpenSSL: start exit 1 with Node's stderr, reload failure), plus the M2-N1 test (P-521 / RSA-1024 reload fails) from R2-03; declined with reasons: R2-02 (concurrent `close()` hang, unreachable: the engine closes once), R2-03 `TLS replacement failed` test (unreachable branch, same config and builder as D7), R2-04 (test-helper write contract; can only fail a test, not pass one wrongly). Regression on `c244db8`: `cargo test` 668 pass; M1 BB 7 files / 38 tests, `recording-process` 2 cases, e2e ingest-compat, metadata-builder V1, BB p7-reload, all through a wrapper that logged 46 Rust binary starts; differential suite Node vs Rust IDENTICAL 10/10 at 1× and 9/9 at max; `main_proxy` (release) passes. **M2 complete** | `c244db8` |
