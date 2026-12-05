# rust-port — M5 design addendum (container image and CI)

Status: CONFIRMED by the user on 2026-12-05 (round 2), together with the tasks file (§6). Round 2 applies the read-only review by review-agent-fable of the design and the task plan (§7), checked by the main agent. No open user question (§5).
Base: M5 requirements `docs/20261205-1755_rust-port_M5-requirements.md` (CONFIRMED round 6; cited as "M5 req", items S1–S6, F1–F21, P1–P8, U1–U5, §5); requirements `docs/20261204-1158_rust-port_requirements.md` §5 D1–D3, §6 M5, G2; design `docs/20261204-1255_rust-port_design.md` H1, H2, R4; traceability `docs/20261204-1255_rust-port_traceability.md`.
`node:` paths are relative to the Node engine repository (branch `rust-port-harness`). "P11 Dn" refers to `node:docs/media-engine-core_P11-packaging-ci_design.md`.

## 0. Facts checked for this design (2026-12-05)

| # | Fact | Evidence |
|---|---|---|
| E1 | `rust:1.98.1-trixie` and `debian:trixie-slim` exist on Docker Hub | Docker Hub tag API, HTTP 200 |
| E2 | Current major versions of the official actions: `actions/checkout` v7, `actions/setup-node` v7 | GitHub API `releases/latest` |
| E3 | The release binary links only `libc` and `libgcc_s` (both in `debian:trixie-slim`). It embeds only `tests/vectors/nodeerr.json` and `tests/vectors/status_codes.json`; there is no `build.rs` | `ldd target/release/neolab-media-engine`; `src/nodeerr.rs:6`, `src/http/h1.rs:737` |
| E4 | A throw-away image built as in M5-D1 (temporary directory, removed afterwards): build 210 s on this machine including the image pulls; `id` = `uid=1000(engine)`; `/app` = the binary only; `ffmpeg version 7.1.5-0+deb13u1`; no missing library; the engine starts and exits 1 on a missing config | `docker build`, `docker run` |
| E5 | Cold build times with `-j 4` (the runner has 4 vCPUs): release 30 s, clippy 31 s, test build 86 s with a 13 GB `target/debug` (5.2 GB of it `incremental`). With `CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=0`: test build 47 s, target directory 0.9 GB | `/usr/bin/time`, `du -sh` |
| E6 | `cargo test` run (already built, `-j 4`): 211 s, 932 passed, 1 ignored. The ten Node black-box process files with `ENGINE_BIN` = the release binary: 19 s, 55 passed (the GPU case ran here) | local runs |
| E7 | GPU cases: `node:test/e2e/container.test.ts:215` (`it.skipIf`, named "(requires an NVENC GPU and the nvidia Docker runtime)"; the e2e command uses `--reporter=verbose`, which lists skipped cases by name) and `node:test/transcode-process.test.ts:114` (when skipped, line 15 logs `skipping NVENC GPU test: no usable h264_nvenc encoder`, P11 D7) | the files; `node:package.json` |
| E8 | `rustup toolchain install` with no argument installs the active toolchain, which a `rust-toolchain.toml` selects. The official Rust images install the minimal profile (no clippy, no rustfmt) | `rustup toolchain install --help` (rustup 1.29.3, also on the runner) |
| E10 | In dash (`/bin/sh` of Debian), `command -v a b` checks only `a` | `sh -c 'command -v ls nosuchcmd cat'` prints only `/usr/bin/ls`, exit 0 |

## 1. Decisions

The user delegated every choice except requirement conflicts and cost. None of the items below is one (§5).

| # | Decision | Reason (first principles) | Alternative (rejected) |
|---|---|---|---|
| M5-D1 | **`Dockerfile`** (M5 req P1). `ARG RUST_IMAGE=rust:1.98.1-trixie`, `ARG RUNTIME_IMAGE=debian:trixie-slim` (tags, as P11 D1; operators may pass a digest). Build stage: `WORKDIR /build`; copy `Cargo.toml`, `Cargo.lock`, `src/`, the two files of E3; `cargo build --release --locked`. Runtime stage: `apt-get install -y --no-install-recommends ffmpeg`, apt lists removed; `useradd --uid 1000 --no-create-home --shell /usr/sbin/nologin engine`; `WORKDIR /app`; only the binary, at `/app/neolab-media-engine`; `/var/cache/cuda` mode 1777 and `ENV CUDA_CACHE_PATH=/var/cache/cuda` (P11 D13); `USER engine`; `ENV NVIDIA_DRIVER_CAPABILITIES=compute,utility,video`; `EXPOSE 1935 8080 8090 9464`; exec form `ENTRYPOINT ["/app/neolab-media-engine"]`, `CMD ["--config", "/etc/neolab-media-engine/config.json"]`; no init process (P11 D4, M5 req F3). The header comment points to `docs/operations.md` §13 | R15.1, R15.2, R15.6, D2. Same Debian release in both stages (same glibc). Same uid, config path and cache path as Node, so the Node operations steps stay valid. Feasible (E4) | A dependency-caching layer (dummy `src`): CI starts every Docker build without a layer cache, so it saves nothing there |
| M5-D2 | **`.dockerignore`** allow-list (P11 D5): `*`, `!Cargo.toml`, `!Cargo.lock`, `!src/`, `!tests/vectors/nodeerr.json`, `!tests/vectors/status_codes.json` | Nothing else (`target/`, configs, keys, test data) enters the build context (R15.1). A missing vector fails the build (`include_str!`), so the build itself checks the list | — |
| M5-D3 | **One toolchain pin: `rust-toolchain.toml`** with `channel = "1.98.1"`, `components = ["clippy", "rustfmt"]`, `profile = "minimal"`. CI installs it with `rustup toolchain install` (E8). The `Dockerfile` does not copy the file (its build image is `rust:1.98.1-trixie`, minimal profile, so the file would make rustup download components during the build); a comment in each file names the other; V5 compares the two versions | M5 req §5 toolchain drift. 1.98.1 is the version M1–M4 were accepted with and already the local default, so local runs do not change | Pinning the runner's 1.100.1 (new lints, re-verification for no requirement) |
| M5-D4 | **Shared CI setup: a local composite action** `.github/actions/setup/action.yml`, used by both workflows after the checkout of this repository. It checks out the Node repository (`actions/checkout@v7`, `repository: NeoJay0705/neolab-media-engine`, `ref:` the full SHA of the M5 req P8 commit, `path: node-engine`); sets up Node 22 (`actions/setup-node@v7`, no cache); runs `npm ci` and `npm run build` in `node-engine`; installs FFmpeg (`sudo apt-get update && sudo apt-get install -y ffmpeg`); runs `rustup toolchain install`; and writes `NODE_ENGINE_DIR=$GITHUB_WORKSPACE/node-engine`, `CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=0` to `$GITHUB_ENV` for the later steps | M5 req F7, P8: one file holds the Node pin, the `node-engine` path and the env, so the two workflows cannot drift apart. The two Cargo settings cut the target directory from 13 GB to 0.9 GB and the test build from 86 s to 47 s (E5) on a small runner disk; debug assertions stay on. Only official actions, current majors (E2, P11 D9) | Copying the steps and env into each workflow (pins and paths to keep equal) |
| M5-D5 | **`.github/workflows/ci.yml`** (M5 req P3): on `push` and `pull_request` to `main`; `ubuntu-24.04`; `permissions: contents: read`; `timeout-minutes: 30`. Steps: checkout; setup (M5-D4); `cargo fmt --check`; `cargo clippy --all-targets --locked -- -D warnings`; `cargo test --locked`; `cargo build --release --locked`; in `node-engine`: `npx vitest run` with the ten full paths `test/main.test.ts`, `test/metrics-process.test.ts`, `test/p2-backend.test.ts`, `test/p2-process.test.ts`, `test/p2-tls.test.ts`, `test/p3-process.test.ts`, `test/p5-process.test.ts`, `test/p7-reload.test.ts`, `test/recording-process.test.ts`, `test/transcode-process.test.ts` and `ENGINE_BIN=$GITHUB_WORKSPACE/target/release/neolab-media-engine`; `docker build -t neolab-media-engine:ci .`; M5-D10 on that image | R15.4, D2, U4 (b). The ten files are the traceability BB files outside `e2e/`. Full paths, because a filter that matches nothing is silent when the others match. The GPU case of `transcode-process` skips on the runner and logs its reason (E7) | The whole Node `npm test` with `ENGINE_BIN` (also runs about 50 in-process Node files that do not test the Rust engine) |
| M5-D6 | **`.github/workflows/e2e.yml`** (M5 req P4): `workflow_dispatch` only; `ubuntu-24.04`; `permissions: contents: read`; `timeout-minutes: 30`. Steps: checkout; setup (M5-D4); `cargo build --release --locked`; `docker build -t neolab-media-engine:e2e .`; in `node-engine`: `npx vitest run --config vitest.e2e.config.ts --reporter=verbose --no-file-parallelism` with the six full paths `test/e2e/container.test.ts`, `test/e2e/ertmp-e2e.test.ts`, `test/e2e/ingest-compat.test.ts`, `test/e2e/metadata-builder.test.ts`, `test/e2e/recording-vod.test.ts`, `test/e2e/transcode-e2e.test.ts`, `ENGINE_BIN` and `ENGINE_IMAGE=neolab-media-engine:e2e`; `cargo test --locked --test recording_s3 -- --ignored` | R15.4; M4-D7. One file at a time for the CPU transcoding assertions on 4 vCPUs (P11 D10). The GPU case is skipped with its name in the verbose list (E7) | — |
| M5-D7 | **No cache, and time limits.** No Cargo, npm or Docker cache step: with M5-D4 a cache would save about 1.5 min of build, and the npm install takes seconds. Limits: `ci` 30 min (estimate 12–15 min from E4–E6: setup, three Cargo builds, `cargo test`, BB, Docker build); `e2e` 30 min (estimate about 12 min: setup, release and Docker build, Node's e2e run of 5.5 min (M5 req F16), the `recording_s3` build and run). A limit only ends a hung job (a test waiting on a port or a child process) early instead of after GitHub's default 6 h; a job that finishes ends at once. If a measured run takes more than half its limit, the limit is revisited with the measurement | M5 req §5 "measure, then set the caches and the limit"; about 2× the estimates | `actions/cache` on `target/`; no limit (a hang shows only after 6 h) |
| M5-D9 | **`container.test.ts` D2 switch** (M5 req P2), the P8 commit on `rust-port-harness`: when `usingEngineBin()` (design H2), case 1 expects `ls -A /app` to equal `["neolab-media-engine"]` and its name says "holds only the engine binary"; otherwise unchanged. Nothing else in the file changes except the import of `usingEngineBin`; `git diff v0.1.0 -- src` stays empty | D3 allows only D2-dependent changes. A literal name, because `ENGINE_BIN` may be a logging wrapper (M4 tasks standing acceptance) whose name differs from the image binary; the file already names `/etc/neolab-media-engine` | `basename(ENGINE_BIN)` (fails with a wrapper) |
| M5-D10 | **No Node.js in the image** (M5 req P7 (1)): `docker run --rm --entrypoint sh <image> -c 'if command -v node || command -v nodejs; then exit 1; fi'` must exit 0 with empty output. It runs in the T1 acceptance and as the last `ci` step on every push | One name per `command -v` (E10). In `ci` it repeats on every image change, so M5 req P7 (6) ("(2) holds for the tagged commit") also covers it. No change to the Node test (D3) | A manual check only (to be redone after every image change) |
| M5-D11 | **G2 documents** (M5 req P6, P8), written by the main agent: `docs/operations.md` from `node:docs/media-engine-core_operations.md`, `docs/metadata-protocol.md` from `node:docs/metadata-protocol.md`. Changes only: (a) D1: at the metric-definition pointer (`node:docs/media-engine-core_operations.md:17`) a sentence that `engine_event_loop_active_seconds_total`, `engine_event_loop_idle_seconds_total` and the `engine_memory_bytes` types `heap_used`, `heap_total`, `external`, `array_buffers` are not exported, and saturation is CPU utilization > 0.8 (requirements D1); (b) D2: §13 Container for M5-D1 (Rust build stage, `engine` uid 1000, `/app` binary, `RUST_IMAGE` / `RUNTIME_IMAGE` digest pinning) and its verification text (this repository's `ci.yml` / `e2e.yml` and Cargo commands; the Node `container.test.ts` with `ENGINE_BIN` and `ENGINE_IMAGE`); (c) R4 / M2-N1 in §10 and the `SIGHUP` rotation text; (d) Node references: documents, examples, load tools and tests as Node-repository paths at the P8 commit, engine-starting commands with `ENGINE_BIN`; capacity figures (lines 64, 114, 148) cite `docs/20261204-2100_rust-port_M1-comparison_report.md` (passthrough) and `docs/20261205-1142_rust-port_M3-transcode_report.md` (transcoding); the reason for a default value (line 57, P4 metadata batching) keeps the Node report. Exception to (d): `docs/metadata-protocol.md` (lines 54, 129) and `config.example.json` (line 30) exist in this repository and stay local paths. All other behavior text is kept word for word | G2, R15.3, C3 | — |
| M5-D12 | **Pushes, runs and the token** (U1, U5, P7): only the main agent pushes and uses the token. The P8 Node commit is pushed before the first push of this repository, because CI checks it out by SHA; `rust-port-harness` is never force-pushed after that. This repository is pushed over SSH through `remote.origin.pushurl` (local config only; F20). The agent starts `e2e.yml` with `POST /repos/{owner}/{repo}/actions/workflows/e2e.yml/dispatches` (`{"ref": "main"}`) and reads runs, jobs and job logs with the U5 token, sent only as a request header and never printed. After the token expiry (U5 fallback) the user starts the run and supplies the two log excerpts of V2 / V3 (or a new token); the agent reads the conclusions from the public API. The M5 close reminds the user to revoke the token | U1, U5, F19, F20 | — |

## 2. Scope (file map)

| Repository | File | Change |
|---|---|---|
| Rust | `Dockerfile`, `.dockerignore` (new) | M5-D1, M5-D2 |
| Rust | `rust-toolchain.toml` (new) | M5-D3 |
| Rust | `.github/actions/setup/action.yml`, `.github/workflows/ci.yml`, `.github/workflows/e2e.yml` (new) | M5-D4 – M5-D7, M5-D10 |
| Rust | `docs/operations.md`, `docs/metadata-protocol.md` (new) | M5-D11 |
| Rust | traceability rows R15.1–R15.6 and `e2e/container`; M5 tasks file | main agent documents |
| Node | `test/e2e/container.test.ts` on `rust-port-harness` | M5-D9 |

No change is planned under Rust `src/` or `tests/`, or under Node `src/` (M5 req F2–F4: R15.2 and R15.6 behavior is already ported).

## 3. Verification

Each row is the only proof of its M5 req P7 item; deleting it leaves that item unproven.

| # | Check (evidence) | P7 | Why it is listed and not deleted |
|---|---|---|---|
| V1 | With the P8 Node commit, `ENGINE_BIN=<release binary or a wrapper that execs it> ENGINE_IMAGE=<image>`, BB `e2e/container` on this machine: 5 passed, 0 skipped (verbose output, image ID); the logged line `image: id -u = 1000`; M5-D10 exits 0 on that image ID | (1) | The artifact that runs, from a cold CUDA cache (the test itself runs each case in a new container with no cache mount and asserts no session failure); uid 1000 (P1) and "no Node.js" are asserted by nothing else |
| V2 | The `ci` run on GitHub: run id, `head_sha`, conclusion `success`; the BB summary `10 passed` files and `54 passed, 1 skipped` cases; the line `skipping NVENC GPU test` | (2) | Only a GitHub run proves the workflow; the skip line proves the GPU case is skipped with a reason, not failed |
| V3 | The `e2e` run started by the agent: run id, `head_sha`, conclusion `success`; the verbose summary with 6 files and the container GPU case listed as skipped | (3) | Only proof that the manually started workflow works on a runner; `head_sha` is needed for the re-run rule of P7 (6) |
| V4 | `diff` of each document against its Node source at the P8 commit: every hunk maps to M5-D11 (a)–(d); the §13 commands match the `Dockerfile` and both workflows; the build, CPU / GPU run, grace period, CUDA cache and GPL note are present. The documents are also in the T6 review scope | (4) | Only proof of S4 / R15.3; the diff makes the check objective, and the review gives a second reader because the main agent writes the documents |
| V5 | End regression with the P8 Node commit (its SHA reported): `cargo test`; the ten BB process files and the six BB e2e files with the image, 0 skipped (the two GPU cases run here); `recording_s3 --ignored`; DF S1–S20 at speed 1 and S1–S14, S19, S20 with B at max (as M4-T4). Also: the P8 SHA in `action.yml` equals the one in the documents and the one used here, and `rust-toolchain.toml` and `RUST_IMAGE` name the same version | (5) | S6 names every part; C3 holds in full only at M5. The pin and toolchain comparison is the only proof of P8 and M5-D3 |
| V6 | In order: (1) commit the V1–V5 results and the updated traceability rows R15.1–R15.6, push; (2) the `ci` run whose `head_sha` is that commit is `success`; if a non-document file changed after the V3 run, V3 is run again first; (3) create the annotated tag `v0.1.0` on that commit and push it; (4) `git ls-remote --tags origin v0.1.0` shows it and `v0.1.0^{}` equals the commit; (5) the V6 evidence goes into the closing report | (6) | Only proof that the tag that services pin is the accepted code (U2); the traceability update is required by P7 |

## 4. Risks

- RK1 Machine-dependent Rust tests on the runner (M5 req §5): the first `ci` run is read in full; a failure is analysed and fixed in the test or the setup, not retried away.
- RK2 The SHA pin breaks CI if its commit becomes unreachable: `rust-port-harness` is never force-pushed after the pin (M5-D12).

## 5. Questions for the user

None. No item conflicts with a confirmed requirement, and none adds cost: standard runners are free in public repositories (M5 req F21), and no cache or paid service is added.

## 6. Tasks

Archived and confirmed together with this design: `docs/20261205-2034_rust-port_M5-tasks.md` (reviewed in round 1 as this section, §7).

## 7. Review round 1 (review-agent-fable, read-only, design and task plan): decisions

No blocker or major finding. Every finding was checked against its evidence by the main agent.

| Finding | Decision |
|---|---|
| F-01 case 1 with `basename(ENGINE_BIN)` fails with a logging wrapper (checked M4 tasks line 16) | Accepted: M5-D9 literal name; V1 allows a wrapper |
| F-02 uid 1000 unchecked (checked `node:test/e2e/container.test.ts:185-186`) | Accepted: V1 reads the logged `id -u` |
| F-03 V6 circular; T7 too short | Accepted: V6 sequence |
| F-04 V2 / V3 evidence without `head_sha` and counts; silent vitest filters | Accepted: V2, V3; full paths in M5-D5, M5-D6 |
| F-05 documents checked only by their writer | Accepted: V4 diff evidence; documents in the T6 review |
| F-06 env repeated in both workflows | Accepted: M5-D4 writes `$GITHUB_ENV` |
| F-07 "no cache" vs the npm cache | Accepted: npm cache dropped (M5-D4, M5-D7) |
| F-08 job logs need a token after expiry | Accepted: M5-D12 |
| F-09 the pinned commit must stay reachable | Accepted: RK2, M5-D12 |
| F-10 the two ported documents are local (checked operations lines 30, 54, 129) | Accepted: M5-D11 exception |
| F-11 traceability update and one-pin rule unchecked | Accepted: V5 (pin and toolchain), V6 (traceability) |
| F-12 §2 sentence; T5 dependency | Accepted: §2, §6 |
| F-13 `e2e` limit without an estimate | Accepted: M5-D7, `e2e` 30 min |
| V2 local half; standing `cargo test` in T1 / T2; T0 merged into T1; T4 (documents) in parallel with T3; T5 after `ci` green | Accepted: §3, §6 (8 tasks → 7, two of them overlapping) |
| N-01 E9 and the 10 GB clause, N-02 image size, N-03 V1 clauses the test asserts, N-04, N-05, N-06, N-08 "Not done", N-09 RK2 / RK3, N-10 | Accepted: removed (N-03 kept as one reason clause) |
| N-07 "the limits are upper limits only" sentence | Partly: M5-D7 and M5-D8 merged; one short clause kept, because a job that waits on a limit was a user concern |
