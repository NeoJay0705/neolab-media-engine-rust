# reliability-fixes (R1) — Requirements

Status: CONFIRMED by delegation. On 2026-12-07 the user split the review `docs/20261207-2237_engine-review_findings.md` into several requirements and stated that this first one (the must-fix items) needs no discussion: the main agent selects and defines it.

## 1. Principle change (user, 2026-12-07)

- PC-1 Requirements come first. Node `v0.1.0` parity (`docs/20261204-1158_rust-port_requirements.md` C3) no longer binds a change: where Node behavior exists only because of the Node language or runtime, the Rust engine is written the Rust way to meet the requirement.
- PC-2 Main-agent interpretation, applied until the user says otherwise: external contracts that private services or operators depend on (RTMP/HLS/HTTP protocols, the control API, the metadata protocol, events, hook, object-storage layout, metric names, config keys) stay as they are unless a requirement changes them explicitly; additions are allowed. Node black-box tests and the differential suite stay as regression checks for behavior that is still required.

## 2. Selection rule for R1

An item of the review is in R1 when it has no user-facing trade-off or cost decision and at least one holds:
- (a) it can freeze, hang, leak or silently degrade the process, or leave orphan processes;
- (b) it is a regression against the engine it replaced;
- (c) it is a configuration trap that turns a valid-looking value into wrong behavior.

## 3. Requirements

| # | Review item | Requirement | Rule |
|---|---|---|---|
| R1.1 | B-1, C-2 | Logging never blocks the engine thread. If stdout cannot take lines, lines are queued in a bounded buffer; when it is full, new lines are dropped and counted, and a warning with the dropped count is logged once lines flow again; the count is exported as a metric. Line order is kept. Before the process exits, queued lines are written, waiting at most a bounded time | a |
| R1.2 | B-2 | A transcoder session's state is freed when the session ends; repeated sessions (restarts) do not grow memory | a |
| R1.3 | B-3 | A panic or uncaught engine error in any engine task (including timer, immediate and microtask callbacks) ends the process with an `error` log line and a non-zero exit code. It must never continue with the scheduler reset | a |
| R1.4 | B-4 | At start the engine raises its soft open-file limit to the hard limit. Accept errors (for example `EMFILE`) do not flood the log: at most one line per listener per interval, carrying the number of errors | a, b |
| R1.5 | B-5 | Every TCP listener uses a listen backlog of 1024 (the kernel may lower it to `net.core.somaxconn`) | b |
| R1.6 | B-6 | Releasing held HLS requests costs time proportional to the requests of the affected connection, not to all held requests; the release order stays the registration order | b |
| R1.7 | B-8 | Durations, timeouts, retry limits, back-off and grace periods use a monotonic clock; wall-clock time is used only for timestamps that are wall-clock values (for example `PROGRAM-DATE-TIME`, `ts`, index times, SigV4 dates) | a |
| R1.8 | B-9 | FFmpeg children (sessions and probes) never outlive the engine process | a |
| R1.9 | B-10 | Once shutdown starts, the process exits within the documented budget even when peers stop reading; if the budget is exceeded it logs an `error` line and exits with a non-zero code | a |
| R1.10 | C-9 | Every config key that sets a timer duration in ms accepts at most 2147483647; a larger value fails the config check (start and reload) instead of becoming 1 ms | c |
| R1.12 | found in T3 | SIGINT and SIGTERM handlers are installed before the first `listening` log line, so a signal sent by a supervisor that waited for that line always takes the graceful path (today a SIGTERM right after `rtmp listening` can kill the process with the default action; same race in Node) | a |
| R1.11 | — | `docs/operations.md` and the design notes describe R1.1, R1.3, R1.4, R1.8, R1.9 and R1.10 for operators | — |

Out of R1 (later requirements, need user decisions): memory (review D-2), documentation-only items (D-3), transcoding infrastructure (I-4..I-7, C-6), admission/metrics semantics and HTTP write timeout (B-7, C-5, C-7, C-8), performance (B-11, B-12), verification (D-5), measurements (D-6).

## 4. Acceptance (what must be shown)

- R1.1: a test where the stdout reader stops: the engine still answers HTTP and timers fire; after the reader resumes, the warning with the dropped count appears; the metric reports the count; lines written before a normal exit are all present.
- R1.2: a test that ends several sessions and shows their state is freed (for example a `Weak` to the session state no longer upgrades).
- R1.3: a test that a panicking task callback leads to the exit path (log line + non-zero code), and a lint rule that blocks spawning engine tasks without the guard.
- R1.4: a test or check of the raised limit (`/proc/<pid>/limits` of the started binary) and a unit test of the log rate limit.
- R1.5: the listen backlog of a started binary (`ss -ltn` Send-Q) is 1024 or the kernel's limit.
- R1.6: existing waiter tests pass unchanged (order) and a test with many held requests on other connections.
- R1.7: tests that a wall-clock step does not change the affected durations (injected monotonic clock).
- R1.8: a test: kill the engine with SIGKILL while a session runs; the FFmpeg child is gone shortly after.
- R1.9: a test that a shutdown with a peer that never reads still exits within the budget.
- R1.12: a process test that sends SIGTERM immediately after reading the first `listening` line exits 0 in repeated runs.
- R1.10: config tests for each key at 2147483647 (accepted) and 2147483648 (rejected).
- All: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and the Node black-box process tests of CI against the release binary pass.
