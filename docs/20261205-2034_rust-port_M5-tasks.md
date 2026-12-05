# rust-port — M5 tasks

Status: CONFIRMED by the user on 2026-12-05 together with the design (round 2). Reviewed together with the design by review-agent-fable (design §7). Not started.

Design: `docs/20261205-1955_rust-port_M5-design.md` (cited as "M5-Dn", "Vn"). Requirements: `docs/20261205-1755_rust-port_M5-requirements.md` (cited as "M5 req"). "Node repo" = the Node engine repository, branch `rust-port-harness`.

Rules: code and tests by subagents, documents, pushes and the token by the main agent. One commit per task and repository after the pre-commit security check. Node-repo commits keep `git diff v0.1.0 -- src` empty. Rust `src/`, `tests/` and `Cargo.*` do not change in T1 or T2, so the standing `cargo test` is not repeated there; it runs in T5. No two local test runs at the same time (they share the GPU, Docker and the CPU timing of the transcoding cases).

| # | Owner | Task | Acceptance (evidence checked by the main agent) | Starts after |
|---|---|---|---|---|
| M5-T1 | subagent | Node repo: M5-D9 (this commit is the M5 req P8 pin). Rust repo: `Dockerfile`, `.dockerignore`, `rust-toolchain.toml` (M5-D1 – M5-D3) | Node diff stat only `test/e2e/container.test.ts`; `npm run typecheck` passes; V1 (the main agent re-runs M5-D10 on the reported image ID) | — |
| M5-T2 | subagent | Composite setup action, `ci.yml`, `e2e.yml` (M5-D4 – M5-D7, M5-D10) with the T1 SHA | The main agent reads the files against M5-D4 – M5-D7; both vitest command lines run locally as written (10 and 6 files matched); `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings` on the pinned toolchain | T1 |
| M5-T3 | main agent | Push the T1 Node commit, set `pushurl`, push this repository; read the `ci` run; start and read the `e2e` run. Failures go to a subagent as correction tasks | V2, V3 | T2 |
| M5-T4 | main agent | Documents (M5-D11), traceability rows R15.1–R15.6 and `e2e/container` | V4 | in parallel with T3 (only `docs/`) |
| M5-T5 | subagent | End regression, runs only, strictly serial | V5 | `ci` green in T3 (may overlap the GitHub `e2e` run; no local run in parallel) |
| M5-T6 | review-agent-neon; code fixes by a subagent, document fixes by the main agent | Review of the implementation and the documents against the requirements and the design; re-run of the affected checks (a non-document change re-runs V3, M5 req P7 (6)) | Findings resolved or decided | T3, T4, T5 |
| M5-T7 | main agent | V6 sequence; remind the user to revoke the token | V6 | T6 |

## Results

| Task | Commit | Result |
|---|---|---|
