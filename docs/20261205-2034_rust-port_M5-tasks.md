# rust-port — M5 tasks

Status: CONFIRMED by the user on 2026-12-05 together with the design (round 2). Reviewed together with the design by review-agent-fable (design §7). DONE (2026-12-05): T1–T7 accepted; M5 and the port are complete.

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
| M5-T1 | Node `79cc9a9` (the P8 pin), Rust `976dff8` | Node diff: case 1 and its import only; typecheck passes. V1 on image `sha256:ca465fe5e3aa…`: `e2e/container` 5 passed, 0 skipped; `id -u = 1000`; `/app` = `["neolab-media-engine"]`; FFmpeg 7.1.5; GPU case from a cold cache, start check 6630 ms; M5-D10 exit 0 (re-run by the main agent); image config user `engine`, entrypoint, cmd and env as M5-D1 |
| M5-T2 | `dac1221` | Files match M5-D4 – M5-D7, M5-D10 (folded commands checked by the main agent); YAML parses; fmt and clippy clean on 1.98.1; the `ci` BB command locally 10 files, 55 passed; the `e2e` file list matches exactly the six files (`vitest list`) |
| M5-T3 | pushes only | Node `rust-port-harness` and this repository's `main` pushed (SSH `pushurl`) after the push check. V2: `ci` run 47521023870 on `dac1221` `success` in 7 min; toolchain 1.98.1; `cargo test` 932 passed, 1 ignored; BB 10 files, 54 passed, 1 skipped with `skipping NVENC GPU test: no usable h264_nvenc encoder`; image built; no Node.js. V3: `e2e` run 47521057243 (started with the token) on `dac1221` `success` in 7 min: 6 files, 20 passed, 1 skipped (the container GPU case, by name); `recording_s3` 1 passed |
| M5-T4 | `661ae99` | V4: every diff hunk against the Node sources maps to M5-D11 (a)–(d); one added correctness qualifier: the PRISM device test was done on the Node engine. Traceability rows updated. Not pushed yet |
| M5-T5 | — (runs only) | On Rust `661ae99` (code = `dac1221`), Node `79cc9a9`: `cargo test` 932 passed, 1 ignored; BB process 10 files, 55 passed, 0 skipped; BB e2e 6 files, 21 passed, 0 skipped (image `ca465fe5e3aa`, built from unchanged inputs); `recording_s3` 1 passed; DF speed 1 S1–S20 identical (20/20); DF B at max S1–S9, S11–S14, S19, S20 identical (15/15; S10 real-time only). Pin SHA and toolchain versions agree. Logs checked by the main agent |
| M5-T6 | this commit | review-agent-neon (implementation and documents against the requirements and the design): no blocker or major finding. N-01 (minor, accepted after checking `node:test/e2e/container.test.ts:9,177-188`): operations §13 now says that `ENGINE_BIN` is only the switch for the `/app` check in the container test. Document-only change, so V3 is not re-run (M5 req P7 (6)) |
| M5-T7 | tag `v0.1.0` on `f7a8030` | V6: only documents changed after the V3 run (`git diff --name-only dac1221..f7a8030`), so V3 was not re-run; `f7a8030` pushed; its `ci` run 47525746739 `success`; annotated tag `v0.1.0` (object `e0b605a`) pushed; `git ls-remote --tags origin` shows `v0.1.0^{}` = `f7a8030`. The user is reminded to revoke the M5 token |
