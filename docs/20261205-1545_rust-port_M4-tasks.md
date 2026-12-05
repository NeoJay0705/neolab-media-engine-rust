# rust-port — M4 tasks

Status: DONE (2026-12-05). All tasks accepted by the main agent; review-agent-neon found no divergence from Node.

Design: `docs/20261205-1530_rust-port_M4-design.md` (cited as "addendum §n" / "M4-Dn"). Requirements: `docs/20261205-1450_rust-port_M4-requirements.md` (cited as "M4 requirements"). Shared design, traceability and M1–M3 rules as in the earlier tasks files. "Node repo" = the Node engine repository, branch `rust-port-harness` from `v0.1.0`.

Done before M4-T1 (main agent, documents):
- Traceability: §1 `recording-process` note, §2 M4 RO row and the end of the `recording.storage` N6 row, §3 DF entries.
- Design: N3 and §2 (tokio `fs`), §6.3 (M4 recording comparison).

Order: strict chain T1 → T2 → T3 → T4 → T5. T0 (Node repo) runs in parallel with T1 and must pass before T4. Each task is one commit in its repository after the pre-commit security check. Nothing is pushed.

Standing acceptance for every Rust task:
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` are clean, including all earlier tests.
- RT files keep the Node case names; the task report lists each translated case with its Node line.
- BB runs use the release binary; a logging `ENGINE_BIN` wrapper must `exec` it.
- Node-repo tasks keep `git diff v0.1.0 -- src` empty.

| # | Repo | Task | Helpers owned | Acceptance (evidence checked by the main agent) |
|---|---|---|---|---|
| M4-T0 | Node | Recording comparison for S6 and S12 (M4 requirements Q2): hook key with `record: true`; a `dir` store per engine side in a temporary directory; wait for the `complete` index and all recording messages before the stop; comparisons (a)–(d) and the per-side checks | — | Gate Node vs Node identical at 1× and maximum speed (or the scenario changed by a recorded user decision) |
| M4-T1 | Rust | Preconditions C2 / C3; `recording::storage` (M4-D1, M4-D2, M4-D3); `AbortSignal` reason and timeout; tokio feature `fs` | — | RT recording-storage (20); RT recording-s3 (5, `--ignored`, with Docker); RT hook `record` bodies (`node:test/recording-process.test.ts:75-92`) |
| M4-T2 | Rust | `recording::recorder` (M4-D3 – M4-D6) | fake store, `holder`, `flush` / `advance` | RT recorder (20) with the RO assertions (addendum §3); RT recording-hub (5) |
| M4-T3 | Rust | N6 `recording.storage` removal (`tests/config_m1_rejections.rs:76-123`, `tests/main_start.rs:1,98-129`, comments `src/config.rs:10,560,570`, `src/engine.rs:8`); engine wiring at the seven `M4:` markers; metrics source | — | BB recording-process (7 engine cases) 3×; BB e2e/recording-vod 3× |
| M4-T4 | Rust + Node | DF Node vs Rust: S6 and S12 with recording; end regression (`cargo test`, M1 BB set, DF all scenarios) with the release binary | — | DF identical; regression clean |
| M4-T5 | Rust | Review by review-agent-neon (implementation vs requirements and the addendum), fixes, re-run of the affected acceptance | — | Findings resolved or decided |

## Results

| Task | Commit | Result |
|---|---|---|
| M4-T0 | Node repo `c39eb85` | New scenarios S19 (S6 input) and S20 (S12 input) with recording. Gate Node vs Node IDENTICAL at speed 1 and with B at max (two runs each by the subagent, one each re-run by the main agent). S6 and S12 unchanged. Negative control (B prefix `other/`) reports a key-set difference. Two failures during development were not reproduced in about 45 later runs; on a recurrence the wait-timeout dump (`recording-wait-<side>.json`) is analysed |
| M4-T1 | `ead8f63` | RT recording-storage 20 cases (+1 wire check: explicit `Host`, `Content-Length: 0`), RT recording-s3 5 cases against SeaweedFS (`--ignored`, no container left), hook `record` bodies 6; `cargo test` 909 passed, 1 ignored; fmt and clippy clean (re-run by the main agent). Free-text error forms differ only where S3 exempts them |
| M4-T2 | `a660bf1` | RT recorder 20 cases (`advance` = paused-clock `sleep` + `settle`; Node attempt counts kept), RT recording-hub 5 cases; RO `ro_released()` (no held state, no timer after `store.close()`) in the cases at Node lines 476, 535, 601, 641, 664, shown to fail with the tick-timer clear disabled; `cargo test` 934 passed, 1 ignored (re-run by the main agent). Form deviations accepted: hub case 112 builds a real backlog instead of setting `writableNeedDrain` by hand (Node values kept); the store ↔ recorder `Rc` link lives for the process, as both do |
| M4-T3 | `b2347b4` | Recorder wired at the seven sites (hub then recorder in one observer, `track` before `store.output`, `closed`, `close` first at shutdown, metrics source only with storage); N6 rejection and its RO tests removed (`check_supported` gone: nothing left to reject), `recording_storage_starts_and_stops_with_exit_0` added. BB recording-process 8/8 ×3, e2e/recording-vod 1/1 ×3, metrics-process + p5-process 15/15; `cargo test` 932 passed, 1 ignored. Re-run by the main agent on a fresh release build: recording-process 8/8, recording-vod 1/1, `cargo test` 932 |
| M4-T4 | — (runs only) | On Rust `b2347b4` (release) and Node `c39eb85`: DF S19 / S20 Node vs Rust IDENTICAL 3× at speed 1 and 3× with B at max; DF S1–S20 at speed 1 IDENTICAL (20/20); DF S1–S14, S19, S20 with B at max IDENTICAL (15 run; S10 is real-time only); M1 BB set + recording-process 46/46; ingest-compat, metadata-builder, recording-vod 4/4; `cargo test` 932 passed, 1 ignored; recording-s3 1 passed. Logs checked by the main agent |
| M4-T5 review | `1bc3b7a` | review-agent-neon (implementation vs requirements and the addendum): no blocker or major finding, no observable divergence from Node; 3 minor internal-quality items fixed without behavior change (N-01 a second borrow with an unchecked index in `failed`; N-02 `clear_timeout` under a `RefCell` borrow in `close`; N-03 clones in `index_settled`, duplicate wakers in `CloseWait`). Re-run by the main agent on `1bc3b7a`: clippy clean, `cargo test` 932 passed, 1 ignored; recording-process 8/8, recording-vod 1/1, DF S19 / S20 Node vs Rust identical |
