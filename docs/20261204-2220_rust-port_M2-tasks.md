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
