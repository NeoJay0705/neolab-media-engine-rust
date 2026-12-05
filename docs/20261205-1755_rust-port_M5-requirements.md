# rust-port — M5 requirements check (container image and CI)

Status: CONFIRMED by the user on 2026-12-05 (round 6). Rounds 1–5: §1 scope agreed; U1, U2, U4, U5 decided. Round 6 applies two consistency fixes from the main agent (R6-1, R6-2) and the second read-only review by review-agent-fable (§7). It changes no user decision and no scope. Next: the M5 design addendum.

Base: requirements `docs/20261204-1158_rust-port_requirements.md` §5 D1–D3, §6 M5, §9 G2 (CONFIRMED); design `docs/20261204-1255_rust-port_design.md` H1, H2, R4; traceability `docs/20261204-1255_rust-port_traceability.md` (`e2e/container`, R15.1–R15.6). M5 adds no new requirement.
`node:` paths are relative to the Node engine repository (tag `v0.1.0`; test harness on branch `rust-port-harness`). The Node behavior is Node phase P11 (`node:docs/media-engine-core_P11-packaging-ci_design.md`).

## 1. What M5 is (plain words)

M5 is the last milestone. After it, the Rust engine replaces the Node engine in full, except for the approved differences (requirements §6: "C3 holds in full only at M5"; §5 D1–D2; design R4 / M2 addendum M2-N1).
- One container image runs the Rust engine with `transcode.encoder` `none`, `cpu` or `gpu`. It has no Node.js. It does not run as root. The config is mounted at run time. `docker stop` drains and exits 0, and `SIGHUP` reloads (R15.1, R15.2, D2).
- The first GPU session works also in a new container without a CUDA cache (R15.6).
- GitHub Actions: on every push and pull request to `main`, the tests and the image build run. The end-to-end tests run in a second workflow that is started by hand (by the agent with the U5 token). GPU tests are skipped on GitHub with a visible reason and still run on the development machine (R15.4, D2).
- The operations and metadata-protocol documents move into this repository, changed for every approved difference (G2; moved from M1 to M5 by `docs/20261204-1255_rust-port_M1-tasks.md:26`). They say how to build and run the image and include the FFmpeg GPL note. The repository does not publish images (R15.3).
- At the end, a release tag (R15.5).

## 2. Scope

| # | Item | Source |
|---|---|---|
| S1 | `Dockerfile` and `.dockerignore` for the Rust engine (R15.1, R15.2, R15.6) | Node R15; D2 |
| S2 | CI workflow (push / PR to `main`) and manual e2e workflow (R15.4) | Node R15.4; D2 |
| S3 | BB acceptance `e2e/container` (5 cases). One assertion changes under D2/D3: `/app` content (`node:test/e2e/container.test.ts:187`) | requirements §6 M5, D3; traceability |
| S4 | G2 documents: operations and metadata-protocol, changed for every approved difference (D1, D2, design R4 / M2-N1) | G2; R15.3; M1 tasks line 26 |
| S5 | Release tag (R15.5) | Node R15.5 |
| S6 | End regression of the whole port (C3 in full): `cargo test`, every BB file, the DF suite, then the review | requirements §6, §8 |

## 3. Verified facts (2026-12-05)

| # | Fact | Evidence |
|---|---|---|
| F1 | M1–M4 are closed and pushed | `888f9ec` = `origin/main`; `docs/20261205-1545_rust-port_M4-tasks.md` status DONE |
| F2 | R15.6 code is already ported: the GPU start check runs the `scale_cuda` probe with a 60 s timeout before the listeners start | `src/transcode/probe.rs:43-45,76-92,337-358`; called at `src/engine.rs:372` |
| F3 | The engine handles `SIGINT`, `SIGTERM` and `SIGHUP` itself. So as PID 1 in a container (no init) the signals still work, like Node P11 D4 | `src/engine.rs:648,700-701` |
| F4 | The engine writes the log lines the container test reads (`engine starting`, `http listening`, `rtmp listening`, `config reloaded`) | `src/engine.rs:361,658,688`, `src/reload/mod.rs:247`; BB runs in M1–M4 |
| F5 | This machine can run every container case, the GPU case too: NVIDIA RTX 5060 Ti, Docker with the `nvidia` runtime, host FFmpeg 6.1.1, Chrome | `nvidia-smi -L`, `docker info` |
| F6 | Both GitHub repositories are public, so a CI job can check out the Node repository without a secret | GitHub API: HTTP 200, `visibility: public` |
| F7 | `cargo test` needs the Node repository: it uses the built `dist`, `examples/hook-server`, `tools/port/builder-bridge.mjs` and `test/fixtures` through `NODE_ENGINE_DIR`. So CI must check out the Node repository at a fixed commit, then run `npm ci` and `npm run build`. It also calls the `ffmpeg`, `ffprobe` and `openssl` command-line tools | `tests/helpers/node.rs:1-13`, `tests/helpers/hook_server.rs:13`, `tests/helpers/codec_vectors.rs:18` |
| F8 | The BB tests live in the Node repository (G2). The Node harness branch `rust-port-harness` (`c39eb85`, pushed) starts the Rust binary through `ENGINE_BIN` and the image through `ENGINE_IMAGE`. `container.test.ts` is not changed there yet. At tag `v0.1.0` there is no `ENGINE_BIN` and the load tool still uses the ELU rule, so tests and tools must be used from the harness branch, not from `v0.1.0` | `git diff --stat v0.1.0 HEAD` in the Node repository (`test/helpers/engine-cmd.ts` added); `git show v0.1.0:tools/loadtest/README.md` |
| F9 | Only one Rust test needs Docker: `recording_s3` (`#[ignore = "needs Docker"]`). No Rust test needs a GPU or Chrome | `tests/recording_s3.rs:423`; grep of `tests/` |
| F10 | Node's `npm test` (CI, on every push) runs the black-box process tests as well as the unit tests. `npm run test:e2e` (manual workflow) runs every file in `test/e2e/`. Two of them (`playback`, `recording-s3`) test the Node engine in-process, not a binary | `node:package.json:14`, `node:vitest.e2e.config.ts`, `node:test/e2e/recording-s3.test.ts:7`; traceability lines 77-78 |
| F12 | Debian 13 still offers FFmpeg 7.1.5 (`7:7.1.5-0+deb13u1`). This is the build that Node P11 verified with every component the engine uses | `apt-cache policy ffmpeg` in `debian:trixie-slim`; Node external facts T4 |
| F13 | Official Rust images on Debian 13 exist with fixed versions (`rust:<x.y.z>-trixie`) | Docker Hub tag list `library/rust` |
| F14 | The GitHub runner `ubuntu-24.04` comes with Rust 1.100.1 (rustfmt; clippy is not listed), Docker 28, Google Chrome, Node.js 22 and OpenSSL. It has no FFmpeg, so `apt-get install ffmpeg` is needed (6.1.1 on Ubuntu 24.04, the same as this machine). The local toolchain is 1.98.1 | `actions/runner-images` `images/ubuntu/Ubuntu2404-Readme.md`; `rustc --version`; `ffmpeg -version` |
| F16 | The Node workflows passed on GitHub with the same design: `ci` took 2.5–4.3 min and the manual `e2e` 5.5 min (2026-12-01). Before that, a `ci` run failed because golden hashes depended on the machine (Node P11 T1c) | GitHub API `actions/runs`; `node:docs/media-engine-core_P11-packaging-ci_tasks.md:3,11,13` |
| F17 | Node P11 used only official GitHub actions, at their current major versions (P11 D9). No official action installs Rust. The runner's `rustup` can install a pinned toolchain and components | `node:docs/media-engine-core_P11-packaging-ci_design.md:17`; `actions/setup-rust` returns 404; F14 |
| F19 | A fine-grained personal access token can be limited to one repository. "Actions: write" starts workflows and can also cancel, re-run, enable or disable workflows and delete runs, logs, artifacts and caches. It cannot change code, workflow files or secrets | GitHub docs "Permissions required for fine-grained personal access tokens", "Repository permissions for Actions" |
| F20 | Pushing: SSH to GitHub authenticates as the repository owner on this machine. This repository's `origin` is an HTTPS URL with no credential helper, so a non-interactive HTTPS push cannot authenticate. The Node repository's `origin` is SSH | `ssh -T git@github.com`; `git config --get-regex credential`; `git remote -v` in both repositories |
| F21 | Cost: standard GitHub-hosted runners are free in public repositories (only larger runners are billed). M5 uses only standard runners, so the CI runs add no cost | GitHub docs "GitHub Actions billing" |

## 4. Decisions (rounds 1–6)

| # | Item | Decision | Reason |
|---|---|---|---|
| P1 | Image | Node P11 D4 (signals: engine as PID 1, exec form, no init), D5 (`.dockerignore` allow-list of the build inputs only) and D13 (writable CUDA cache path) are kept. D1–D3 are replaced: the build stage is an official Rust image on Debian 13 (`cargo build --release --locked`); the runtime stage is `debian:trixie-slim` with Debian's FFmpeg; `/app` holds only the binary; a non-root user with uid 1000 is created (the Debian image has none); the same config path in `CMD` | R15.1 and D2. The same `CMD` path and uid keep the Node operations steps (mounts, file modes) valid |
| P2 | D2 change in `container.test.ts` (Node repository) | With the design H2 switch (`ENGINE_BIN` set), case 1 expects `/app` to hold only the engine binary instead of `dist` and `package.json`. The other four cases do not change | D3 allows only D2-dependent changes. H2 already names the switch (`docs/20261204-1255_rust-port_design.md:85`) |
| P3 | CI on push / PR to `main` (U4 (b)) | Check out the Node repository at the pinned commit (P8), `npm ci`, `npm run build`, install FFmpeg. Then `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`. Then run the Node black-box process tests (not e2e) with `ENGINE_BIN` = the release binary. Then `docker build` | Node CI runs its black-box process tests on every push (F10), so this keeps the same coverage. fmt and clippy are the standing acceptance of every M1–M4 task. A pinned commit stops changes on the Node branch from breaking this CI |
| P4 | Manual e2e workflow | The same setup, `docker build -t <tag>`, then the six BB files of Node `test/e2e/` (`container`, `ertmp-e2e`, `ingest-compat`, `metadata-builder`, `recording-vod`, `transcode-e2e`) one file at a time with `ENGINE_BIN` and `ENGINE_IMAGE`, and `cargo test --test recording_s3 -- --ignored` (the runner has Docker). Not the two Node in-process files (F10) | R15.4. M4-D7 left it to M5 to decide where the Docker test runs. One file at a time because the CPU transcoding cases assert frame rate and bitrate on the 4-vCPU runner (`node:.github/workflows/e2e.yml`) |
| P5 | DF suite in CI | Not in CI. It stays a manual run, as in M1–M4 | Node CI has no DF suite. DF needs both engines and takes a long time |
| P6 | G2 documents | `docs/operations.md` and `docs/metadata-protocol.md`, ported from `node:docs/media-engine-core_operations.md` and `node:docs/metadata-protocol.md`. Changes: D1: where the documents point to the Node metric definitions (`node:docs/media-engine-core_operations.md:17`), a sentence names the D1 metrics (requirements F3) as not exported and gives the CPU > 0.8 saturation rule; D2: container section (no Node.js, `/app` holds the binary, build with Cargo) and the verification text (this repository's two workflows and Cargo commands, the Node `container.test.ts` with `ENGINE_BIN` and `ENGINE_IMAGE`); design R4 / M2-N1: TLS and rotation sections (RSA keys under 2048 bits and EC P-521 keys fail at start and at reload); every reference to a Node-repository document, example, load tool or test becomes a Node-repository path at the P8 commit, and commands that start the engine use `ENGINE_BIN` (G2); references that give capacity figures point to this repository's measurement reports (M1 comparison, M3 transcoding), references that explain a default value keep the Node report. All other behavior text stays the same | G2; R15.3; M1 tasks line 26 ("updated for all approved differences"); C3; F8 |
| P7 | Acceptance | (1) BB `e2e/container` 5/5 on this machine, the GPU case in a new container with no CUDA cache; and on the built image `node` and `nodejs` are each not found (checked one name at a time, R6-2). (2) CI `success` on GitHub, with the GPU skip reason in the `ci` log. (3) The manual e2e workflow `success` once; the agent starts it with `workflow_dispatch` and the U5 token and reads the conclusion and the logs. (4) The documents cover building the image, CPU and GPU runs, the termination grace period, the CUDA cache, the FFmpeg GPL note and every P6 change, and they match the `Dockerfile` and both workflows. (5) S6 (end regression) and the review. (6) Last (R6-1): the annotated tag `v0.1.0` on the commit that records the accepted results; `git ls-remote --tags origin` shows it and `v0.1.0^{}` equals that commit; (2) holds for that commit; if any file other than documents changed after the e2e run of (3), (3) is run again first. The traceability row R15.1–R15.6 is updated to these checks | Node P11 acceptance (`node:docs/media-engine-core_requirements.md:359`; P11 design V7–V9, `node:docs/media-engine-core_P11-packaging-ci_design.md:33-35`); U2 |
| P8 | One Node pin | One commit of `rust-port-harness` that includes the P2 change. CI, the documents (P6) and the local acceptance (P7 (1), S6) all use this commit | F8: `v0.1.0` has no `ENGINE_BIN`; the Node `main` neither |
| U1 | Pushes during M5 | **Decided: yes** (user). This repository's `main` (so that CI runs) and the Node `rust-port-harness` branch (P2), each push only after its pre-commit security check passes. This repository is pushed over SSH (F20) | R15.4 is accepted only by runs on GitHub |
| U2 | Release tag | **Decided: `v0.1.0`** (user; the same as `Cargo.toml`). Behavior: Node `v0.1.0` minus the approved differences (§5 D1–D2, design R4 / M2-N1). Annotated tag on the accepted commit, pushed after acceptance | A tag that services pin is a release decision |
| U4 | Reading of D2 "CI uses Rust commands instead of `npm test`" | **Decided: (b)** (user): Cargo replaces Node's own build and unit tests, and the Node black-box process tests run against the Rust binary (P3) | The black-box tests stay the acceptance oracle (C5) |
| U5 | How the agent starts the e2e workflow and reads the logs | **Decided: (A)** (user; token created). A fine-grained token: only this repository, only "Actions: read and write", expiry 7 days, in a file outside every repository with mode 0600. The agent sends it only as a request header; the value is never printed, logged or committed. **Check passed** 2026-12-05: file mode and location, authenticated read 200, expiry 2026-12-12 11:26 UTC, write limited to this repository, no Contents write, no Secrets access. Closing step of M5: remind the user to revoke the token. If M5 runs past the expiry: the user starts the run and the agent reads the public API (option (B)) | Only option where the agent both starts the run and reads the full logs. Risk limited to F19 |

Not asked: a `README.md`. G2 (confirmed) lists the deliverables without one.

## 5. Possible problems (inputs to the design)

- CI time: the Rust CI builds several times (debug for `cargo test`, clippy, release for the BB tests, release again inside `docker build`). Measure, then set the caches and the limit.
- Toolchain drift: the runner's and the Rust images' toolchains move ahead of the local one (F13, F14); a newer clippy can fail `-D warnings` with no code change. Pin one toolchain for CI, the image build and local runs.
- Machine-dependent tests: Node CI once failed on machine-dependent golden hashes (F16). The first CI run is checked for tests that depend on this machine.

## 6. Review rounds

Round 3 (review-agent-fable, round 1): findings F-01–F-15 and nine "unnecessary" items, all accepted after checking; F-04 was later corrected by round 6 F-03 (the D1 change is a sentence at the metric pointer, not an omission).

## 7. Round 6 (main agent and review-agent-fable round 2): decisions

Every finding was checked against its evidence by the main agent.

| Finding | Decision |
|---|---|
| R6-1 (main agent) tag before S6 and the review | Accepted: P7 (6), tag last |
| R6-2 (main agent) "no Node.js" has no check | Accepted: P7 (1). Reviewer suggestion to repeat the check in the workflows: left to the design |
| F-01 P7 (3) said "the user starts it", U5 decided the agent | Accepted: P7 (3), §1 |
| F-02 references and commands at `v0.1.0` have no `ENGINE_BIN` (checked `git show v0.1.0:tools/loadtest/README.md`, `test/helpers/engine-cmd.ts` added after the tag) | Accepted: F8, P6, P8 |
| F-03 neither document names a D1 metric, but operations line 17 points to the Node P4 design §3, which defines them (checked) | Accepted: P6 D1 sentence |
| F-04 `command -v node nodejs` in dash checks only the first name (checked: `sh -c 'command -v ls nosuchcmd cat'` prints only `ls`, exit 0) | Accepted: P7 (1) one name at a time |
| F-05 tag check weaker than Node V9; CI and e2e for the tagged commit | Accepted: P7 (6) |
| F-06 stale U1 / U4 conditionals, status line | Accepted: removed, status updated |
| F-07 P1 also replaces P11 D1 and D3; Debian has no uid 1000 user | Accepted: P1 |
| F-08 case 1 is lines 176–192 | Accepted (the round 6 text no longer cites the range) |
| F-09 operations §13 verification text names Node workflows and `npm test` | Accepted: P6 D2, P7 (4) |
| F-10 capacity references to Node reports | Accepted: P6 (capacity figures from this repository's reports; default-value reasons keep the Node report) |
| F-11 no token revoke step or expiry fallback | Accepted: U5 |
| F-12 cost not stated | Accepted: F21 (checked GitHub billing docs) |
| N-01 round history, N-02 conditionals, N-03 U5 detail, N-04 F18 and the F16 last sentence, N-05 duplicate versions in §6, N-06 `pushurl` detail, N-07 P1 file-level detail, N-09 round-3 table | Accepted: reduced or removed. The `.dockerignore` file list and the `pushurl` mechanism move to the design |
| N-08 move §6 (possible problems) to the design | Partly: kept as three short bullets (§5), because potential problems belong to the requirements check; their handling is in the design |
| N-10 §1 duplicates §2 | Not accepted: §1 is the plain-language summary for the user |
