# rust-port — M2 design addendum (PROXY protocol, SIGHUP credential reload)

Status: CONFIRMED by the user on 2026-12-04 (Q1 go, M2-N1 accepted, rest as decided in §0.2). History: round 3 (2026-12-04). Round 2 applies the read-only review by review-agent-fable (findings F-01–F-15, §7). Round 3: the user delegated every choice except requirement conflicts and cost (§0.2). Pending: Q1 and M2-N1 only.
Base: requirements `docs/20261204-1158_rust-port_requirements.md` §6 M2; design `docs/20261204-1255_rust-port_design.md` (rules P1–P7, N1–N6, R4 apply unchanged); traceability `docs/20261204-1255_rust-port_traceability.md`.
`node:` paths are relative to the Node engine repository at tag `v0.1.0`.

## 0. Preconditions

| # | Item | State |
|---|---|---|
| C1 | M1 go by the user (requirements §6; report `docs/20261204-2100_rust-port_M1-comparison_report.md`) | go (user, 2026-12-04) |
| C2 | M1 acceptance still holds at `883e1b2` | checked 2026-12-04 21:2x: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` clean; `cargo test` 63 suites / 600 tests pass. Uncommitted since then: this document and a note in the report (docs only) |
| C3 | `$NODE_ENGINE_DIR/dist` is built from the `v0.1.0` sources (used by the Node parity checks, as in M1) | checked in M2-T1 |

### 0.1 Open questions for the user (from the M1 go/no-go evaluation)

| # | Question | Facts | Proposal |
|---|---|---|---|
| Q1 | M1 go / no-go (requirements §6) | Output identical to Node (T8). Capacity per core ≈ 1.9–2.1× by process CPU, ≈ 1.7–2× by core CPU (report §4). Lateness p99 lower at ≥ 100 streams (21–32 vs 52–63 ms), higher at ≤ 50 streams (46–57 vs 34–45 ms), all far below the 500 ms rule. RSS ≈ 190 MB lower at low counts, ≈ equal per stream | go |
| Q2 | Milestone order. Requirements §6 gives M2 → M3 → M4 → M5; the container image comes in M5, so until then the Rust engine cannot run in the existing container deployment (Node R15) | Moving M5 earlier: (1) changes the confirmed requirements §6; (2) cannot pass M5 acceptance in full, because one container case needs `transcode.encoder: cpu` (M3, `node:test/e2e/container.test.ts:211`); (3) needs the G2 operations document earlier | Keep the order unless a passthrough-only production deployment before M3/M4 is wanted |
| Q3 | Investigate the Rust core-vs-process CPU gap (report §4) before M2 | The gap does not change the capacity conclusion; the cause is unknown; Node also shows core < process at 10 streams (0.081 vs 0.112), so the two figures are not exact for either engine | Not before M2; only if a "CPU per stream" figure is used outside this project |
| Q4 | Expectation for M3 | Transcoding capacity is FFmpeg's (requirements F4); the Rust gain there is only the engine-side cost per stream | Information only: the M3 gain is expected to be smaller than M1's |

### 0.2 Round 3 decisions (user instruction 2026-12-04: decide from the requirements; ask only on requirement conflicts or cost)

| # | Decision | Reason |
|---|---|---|
| Q1 | **Go** (user, 2026-12-04) — asked because | Requirements §6 makes go/no-go the user's decision, and "go" commits the cost of M2–M5 |
| Q2 | Keep M2 → M3 → M4 → M5 (decided) | The confirmed order; moving M5 changes requirements §6 and cannot pass M5 acceptance before M3 |
| Q3 | Not investigated (decided) | No requirement uses the per-stream CPU figure; the go/no-go rests on capacity, which holds by both figures |
| Q4 | Information only | — |
| M2-N1 | **Accepted** (user, 2026-12-04) — asked because | A new deviation from C3 at run time; design R4 was accepted on the ground that the failure is at start only (requirements S4: deviations need the user's approval); the alternative is a cost |
| M2-N2, §2–§6 | Accepted (decided) | Follow C3 / P2 and the review; no requirement conflict, no extra cost beyond M2 scope |

## 1. Decisions

| # | Topic | Proposal | Why | Alternative | Confirm |
|---|---|---|---|---|---|
| M2-N1 | Design R4 (RSA < 2048 bits and EC P-521 keys are unusable with rustls) during a reload | A reload with such a key **fails** (all-or-nothing, `config reload failed` with Node's text `<name>: keyPath <p> is not a valid private key`, `engine_config_reloads_total{result="failure"}` +1); the engine keeps running with the old certificate. Node would accept the key | Same deviation as accepted for start (R4), now also at run time. The operator sees it in the log and the metric; nothing running breaks | Add a second TLS stack (OpenSSL binding) only for these key types | **yes** |
| M2-N2 | Address text forms | Port Node's forms explicitly (design P2) in a module `nodenet`: `net.isIPv4` / `net.isIPv6` and the `SocketAddress` IPv6 text for PROXY addresses; for the TCP peer address (`remoteAddress`) Node's form including the zone suffix of link-local peers (`%<ifname>`) | Checked 2026-12-04: Node prints `::1.2.3.4` and `::0102:0304` as `::1.2.3.4`, Rust `Ipv6Addr` prints `::102:304`; Node `isIPv6("fe80::1%eth0")` is `true`, Rust parsing rejects it; a link-local peer is `fe80::…%<ifname>` in Node, the Rust M1 text has no zone. Keeping C3 (identical) needs no deviation approval; the peer-address part fixes a latent M1 difference | Rust std forms: a deviation that needs approval (requirements S4) | no (follows C3, P2) |

## 2. Scope (requirements §6 M2)

| Rust module | Node source | M2 change |
|---|---|---|
| `nodenet` (new) | Node runtime: `net.isIPv4`, `net.isIPv6`, `SocketAddress` IPv6 text, `socket.remoteAddress` | M2-N2 |
| `rtmp::proxy` (new) | `rtmp/proxy.ts` | Full port of `ProxyParser` (v1, v2, incremental) |
| `rtmp::server` | `rtmp/server.ts:67-90, 139-175, 214-239, 281-287` | PROXY header read per listener flag; one prefixed stream (§3); slot accounting; `close()` of sockets in the header read or the TLS handshake, with their logs; peer address through `nodenet` |
| `reload` (`index`, new) | `reload/index.ts` | Full port: D7 validate → D6 `ignoredKeys` → D8 apply → D9 log → D10 metric; `running()`. The `load` injection of Node is not ported (no Node test uses it) |
| `config` | — | Remove the two N6 start rejections of `rtmp.proxyProtocol` / `rtmps.proxyProtocol`; a function that gives the Node `Config` JSON shape (§3) |
| `engine` (main) | `main.ts:120-122` | SIGHUP calls `reload(configPath)` on the engine thread; replaces the M1 "logged and ignored" |

Already ported in M1 and used unchanged (verified by the review): `reload::credentials` and the secrets read at use time (hook `src/rtmp/connection.rs:852`, events `src/events.rs:483`, control and metadata `src/control/server.rs:366`, Shield `src/http/server.rs:440`), `HttpServer::set_tls` (`src/http/server.rs:745`), `RtmpServer::set_secure_context` (`src/rtmp/server.rs:525`), `engine_config_reloads_total` exported at 0 (`src/metrics/engine.rs:238-252,416`).

## 3. Port details

- PROXY header read (`node:src/rtmp/server.ts:139-175`): the raw socket counts against `rtmp.maxConnections` from accept; timeout `rtmp.idleTimeoutMs`; any failure closes the socket and logs `proxy header rejected` at `debug` with `detail` = the parser message, the Node errno code (`nodeerr`), `socket_closed` or `timeout`. No hook request for a rejected socket. The header is read directly from the `TcpStream` in reads of up to 64 KiB (Node's read size), not through `netsock::Socket`, whose paused read-ahead could consume bytes that belong to TLS or RTMP. The header timer is cleared on every exit (done, rejected, timeout, close).
- Hand-over: the header address (or the peer address for `UNKNOWN` / `LOCAL` / UNSPEC / UNIX) becomes `remoteAddress`. The bytes read after the header are ingested by the connection after it resumed the socket, in Node's order (`node:src/rtmp/server.ts:132-136`), so bytes pipelined behind the header stay unread while the admission hook is pending; only these bytes count in `onIngestBytes`, not the header.
- RTMPS: one prefixed stream type (prefix possibly empty) that yields the bytes read after the header, then the socket, and passes write / flush / shutdown through, so the RTMPS write flush (T9 fix R-03) holds. Closing either side frees the raw slot. `tls handshake failed` logs the header address.
- `close()` (`node:src/rtmp/server.ts:281-287`): sockets still in the header read or the TLS handshake are destroyed and log the same lines as Node (`proxy header rejected … socket_closed`, `tls handshake failed … socket_closed`). The M1 handshake path that aborts without a log is fixed with it (same function).
- Reload uses `config::load_config` (full schema, no N6 start rejections): requirements §6 limits the rejection to start, and `node:test/reload.test.ts:511-517` expects `transcode.*` changes to be accepted and listed as ignored. It runs synchronously on the engine thread with std I/O (design N3), so two reloads never overlap (Node P7 D1). Two SIGHUPs that arrive before the handler runs may give one reload (signal coalescing, also possible in Node); accepted.
- `ignoredKeys` flattens Node's parsed `Config` object (`node:src/reload/index.ts:40-72`). A Rust function turns the Rust `Config` into the same JSON shape (same key paths, defaults filled, absent optional keys absent), because the key paths appear in the `ignored` log field. Checked against the live Node module (§4).
- `prepareTls`: `load_tls_material`, then the rustls server config; failure text `<name>: certificate and key could not be loaded into a TLS context`. D8 order as Node: TLS swaps, then the credentials, then the running config. An `Err` from `HttpServer::set_tls` maps to Node's `TLS replacement failed: Error` before the credentials change. The Node branch `unexpected error: <name>` has no Rust counterpart (no other error type reaches that point; no panic catching).

## 4. Verification

Each item is kept only because removing it would leave a requirement unverified (review table in §7).

| Check | Method | Why it cannot be dropped |
|---|---|---|
| proxy.test.ts (15 cases) | RT | The only expected-value check of the parser rules (Node R3.9) |
| rtmp-proxy.test.ts (13 blocks, 25 cases: 7 headers × 2 listeners + 11) | RT | The only check of the header address reaching the hook and logs, the pause order, slot release and the timeout |
| reload.test.ts (18) | RT | The only check of all-or-nothing, presence rules and the running config (Node R9.7) |
| p7-reload.test.ts (1) | BB, 3× (timing-based) | Named by requirements §6 M2; the only check of SIGHUP → reload in the binary and the exported metric |
| `ProxyParser` parity with the live Node parser: the test headers, seeded mutations and an address corpus (IPv4/IPv6 texts, zone ids, mapped and compatible forms); report gives seed and counts | RO | Byte-level edges (Latin-1, partial-prefix rejection order, port and field limits) and the M2-N2 forms are not in the 15 cases; the Node parser calls `net.isIPv4` / `isIPv6` / `SocketAddress` itself, so one corpus covers both |
| Peer-address form: the `nodenet` formatter for a link-local `SocketAddrV6` with scope id gives `<addr>%<ifname>` | RO | The only check of the M2-N2 peer-address part |
| `ignoredKeys` parity with the live Node module: the flattened leaf map of each config (every leaf changed once, optional leaves `rtmp.maxStreams`, `hls.holdTimeoutMs`, `shutdown.maxDrainWaitMs`, `recording.storage` absent / dir / s3, the three presence blocks) and the resulting key lists | RO | `ignored` is a documented log field; the 18 reload cases touch about 8 of about 90 key paths |
| Header timer cleanup (done / rejected / timeout / close) added to `tests/handshake_timers.rs` | RO | The M1 review found this bug class (R-07); no Node test sees a leaked timer |
| `tests/main_proxy.rs`, run with `cargo test --release --test main_proxy`: v1 publish on RTMP, v2 publish on RTMPS (header and ClientHello in one write) → the hook gets the header address; then one idle connection without header and one RTMPS connection with header but no ClientHello, SIGTERM → exit 0 | RO | The only check of the N6 removal and the PROXY path in the binary, of TLS over the prefixed stream in the binary, and of `close()` with sockets in the header read / handshake (a missed destroy blocks the exit) |
| Regression once at M2-T4: `cargo test`, the M1 BB set (9 files + 2 `recording-process` cases), the differential suite (10 scenarios) with the release binary | BB, DF | The accept path and the signal wiring change |

Removed or changed with the N6 removal: `tests/main_sighup.rs` (M1-only behavior ends); `tests/main_start.rs:100-119` (two proxy cases, removed) and `:153-164` (combined case, rewritten without proxy); `tests/config_m1_rejections.rs` proxy cases at `:54-88` (removed) and the mixed cases at `:139-166` (rewritten with `transcode` / `recording`); comments in `src/rtmp/server.rs:3-4`, `src/rtmp/mod.rs:2`, `tests/helpers/rtmp_client.rs:2`.
Not done: no differential scenario for PROXY (the media path is unchanged; the different output is the address, covered above); no load comparison (the header is parsed once per connection, outside the data path).

## 5. Risks

- RK1 Node address forms (M2-N2): parity corpus and the peer-address test.
- RK2 `ignoredKeys` shape: parity with the live Node module.
- RK3 TLS over the prefixed stream: rtmp-proxy RTMPS cases and `main_proxy`.
- RK4 Header read through a buffered socket or a leaked header timer: direct `TcpStream` read and the timer test.

## 6. Proposed tasks (draft; moved to `docs/<date>_rust-port_M2-tasks.md` when confirmed)

Before M2-T1 (main agent, documents): after the user confirms this addendum, the traceability is updated (§2 Rust-only tests: SIGHUP and the N6 proxy rows end, M2 rows added; §3 R3.9 and R9.7 "verified by"), design §6.2 RO definition gets "(c) parity checks against the live Node module where the Node tests do not cover an observable output", and the M2-tasks file is created.
Strict chain; standing acceptance as in M1 (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` clean including earlier tests; RT files keep the Node case names). One commit per task after the pre-commit security check. No Node-repository change is needed.

| # | Task | Acceptance (evidence checked by the main agent) |
|---|---|---|
| M2-T1 | `nodenet`; `rtmp::proxy`; peer address through `nodenet` | RT proxy (15); parser parity with Node (test headers, seeded mutations, address corpus; seed and counts reported); peer-address test |
| M2-T2 | `rtmp::server` PROXY path, prefixed stream, close-time logs; remove the N6 proxy rejections and change the tests listed in §4; harness / client helpers for PROXY and RTMPS prefix | RT rtmp-proxy (25 cases), 5× stable; timer test; `cargo test --release --test main_proxy` |
| M2-T3 | `reload` with `load_config`, `TLS replacement failed` mapping, Node `Config` JSON shape, SIGHUP wiring; remove `tests/main_sighup.rs` | `ignoredKeys` parity; RT reload (18), 5× stable; `ENGINE_BIN=<release binary> npx vitest run test/p7-reload.test.ts` 3× |
| M2-T4 | Review by review-agent-neon (implementation vs requirements and this addendum), fixes, regression | Findings resolved or decided; M2-T1–T3 acceptance and the §4 regression re-run |

## 7. Review round 1 (review-agent-fable, read-only) — decisions

| Finding | Decision |
|---|---|
| F-01 reload must use `load_config`, not the start loader | Accepted (§3) |
| F-02 `close()` with sockets in header read / handshake unverified | Accepted (§4 `main_proxy`) |
| F-03 incomplete list of M1 tests to change | Accepted (§4) |
| F-04 link-local peer zone suffix; peer-address change unverified | Accepted, option (b): Node form with zone, plus a test (M2-N2); re-checked by the main agent (Node `remoteAddress` `fe80::…%<ifname>`) |
| F-05 `TLS replacement failed` mapping | Accepted (§3) |
| F-06 close-time logs, M1 handshake path without log | Accepted (§3) |
| F-07 binary check: RTMPS and release profile undefined | Accepted (§4 `main_proxy`) |
| F-08 `ignoredKeys` vectors need the live Node module; corpus | Accepted (§4) |
| F-09 Q1 lateness wording | Accepted (§0.1 Q1; report §3 and M1-tasks T10 line corrected) |
| F-10 Q2 consequences | Accepted (§0.1 Q2) |
| F-11 document updates have no owner | Accepted (§6 preamble) |
| F-12 buffered header read, header timer | Accepted (§3, §4, RK4) |
| F-13 one prefixed stream type | Accepted (§3) |
| F-14 merge address vectors into parser parity | Accepted (§4) |
| F-15 small inaccuracies (case count, line range, key text, C2, unused `load`, SIGHUP coalescing, Q3 note) | Accepted (§0, §0.1 Q3, §1, §2, §3, §4) |
