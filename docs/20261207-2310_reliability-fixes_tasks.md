# reliability-fixes (R1) — Tasks

Design: `docs/20261207-2310_reliability-fixes_design.md`. Every task: implementer `system-execution-agent`, sequential (shared `target/`), acceptance by the main agent, then one commit by the main agent after the pre-commit security check. Standing acceptance of every code task: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass.

| Task | Req / design | Files (main) | Acceptance evidence | Status |
|---|---|---|---|---|
| T1 | R1.1 / D1 | `src/log.rs`, `src/main.rs`, `src/engine.rs`, `src/metrics/` | Stalled-stdout test (engine keeps serving, warning + metric after resume); exit flush test | DONE |
| T2 | R1.3 / D3 | `src/task.rs` (new), every `spawn_local` site, `src/engine.rs` | Panic-in-task test reaches the handler; source-scan test; no `spawn_local(` outside `src/task.rs` | DONE |
| T3 | R1.9 / D9 | `src/engine.rs` | Watchdog expiry logs and exits 1 (child-process test); normal SIGTERM exits 0 without the deadline line. A real await hang could not be provoked in the binary (h1 writes watch the kill signal; listener closes have their own grace) | DONE |
| T4 | R1.4, R1.5, R1.12 / D4, D5, D12 | `src/main.rs`, `src/rtmp/server.rs`, `src/http/server.rs`, `src/http/listener.rs`, `src/metrics/server.rs` | `/proc/<pid>/limits` raised; `ss -ltn` backlog 1024 (or somaxconn); rate-limit unit test | DONE |
| T5 | R1.2, R1.8 / D2, D8 | `src/transcode/transcoder.rs`, `session.rs`, `probe.rs` | `Weak` test after several sessions; SIGKILL engine → FFmpeg child gone | DONE |
| T6 | R1.6 / D6 | `src/hls/waiters.rs` | Existing waiter tests unchanged; many-held test | DONE |
| T7 | R1.7 / D7 | `src/hls/store.rs`, `src/recording/recorder.rs`, `src/transcode/*`, `src/metadata/hub.rs`, `src/rtmp/connection.rs` | Wall-clock-step tests per site | DONE |
| T8 | R1.10 / D10 | `src/config.rs` | Boundary tests per key  Also bounds `hls.maxSegmentDurationSec` to 715827 (3 × it × 1000 ms is the default hold timer) | DONE |
| T9 | R1.11 / D11 | `docs/operations.md` | Main agent writes | DONE |
| T10 | all | — | Node black-box process tests (CI list) against the release binary; review by `review-agent-neon` | DONE (55/55 black-box tests; review findings → T11) |
| T11 | R1.3, R1.7, R1.8, R1.9 | `src/log.rs`, `src/engine.rs`, `src/transcode/{session,transcoder}.rs`, tests | Review corrections: per-instance `mono_clock` origin; watchdog cancelled after the steps and budget + 2000 ms; 5-argument `prctl`; transcoder passes its clock to sessions; stall and `startedAt` tests that fail on wall-clock code; wider spawn scan | DONE |
| T12 | R1.3, R1.9 | `src/watchdog.rs`, `src/engine.rs`, `tests/task_spawn_scan.rs` | Second review: a cancel after the watchdog expired no longer lets the engine exit 0 (state Armed/Cancelled/Expired, `cancel` returns false after expiry); spawn scan also rejects `tokio::task::spawn` and turbofish forms | DONE |
| T13 | R1.9 | `src/watchdog.rs`, `tests/shutdown_watchdog.rs` | Third review: `cancel` is `#[must_use]`; watchdog tests wait on channel disconnection instead of short budgets and sleeps | DONE |
