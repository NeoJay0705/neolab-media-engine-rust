# rust-port — M4 tasks

Status: IN PROGRESS.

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
