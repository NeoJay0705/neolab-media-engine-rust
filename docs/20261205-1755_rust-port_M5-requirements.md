# rust-port — M5 requirements check (container image and CI)

Status: CONFIRMED by the user on 2026-12-05 (round 5: §1 scope agreed; U1, U2, U4, U5 decided). Next: the M5 design addendum (based on this document and §4 P1–P7, §6).
- Round 1: scope, facts, proposals P1–P7, questions U1–U3.
- Round 2: external tools and services checked (F12–F17); U4 added (P3 vs D2).
- Round 3 applies the read-only review by review-agent-fable (findings F-01–F-15 and nine "unnecessary" items). All were accepted after checking (§7). F11, F15 and U3 removed.
- Round 4: the user answered U1 "yes, but is there a safe way for the agent to start the workflow and read the result itself?", U2 agree, U4 agree. Facts F18–F20 checked; U5 added.
- Round 5: the user chose U5 (A) and created the token. The agent checks it before use (U5).

Base: requirements `docs/20261204-1158_rust-port_requirements.md` §5 D1–D3, §6 M5, §9 G2 (CONFIRMED); design `docs/20261204-1255_rust-port_design.md` H1, H2, R4; traceability `docs/20261204-1255_rust-port_traceability.md` (`e2e/container`, R15.1–R15.6). M5 adds no new requirement.
`node:` paths are relative to the Node engine repository (tag `v0.1.0`; test harness on branch `rust-port-harness`). The Node behavior is Node phase P11 (`node:docs/media-engine-core_P11-packaging-ci_design.md`).

## 1. What M5 is (plain words)

M5 is the last milestone. After it, the Rust engine replaces the Node engine in full, except for the approved differences (requirements §6: "C3 holds in full only at M5"; §5 D1–D2; design R4 / M2 addendum M2-N1).
- One container image runs the Rust engine with `transcode.encoder` `none`, `cpu` or `gpu`. It has no Node.js. It does not run as root. The config is mounted at run time. `docker stop` drains and exits 0, and `SIGHUP` reloads (R15.1, R15.2, D2).
- The first GPU session works also in a new container without a CUDA cache (R15.6).
- GitHub Actions: on every push and pull request to `main`, the tests and the image build run. The end-to-end tests run in a second workflow that is started by hand. GPU tests are skipped on GitHub with a visible reason and still run on the development machine (R15.4, D2).
- The operations and metadata-protocol documents move into this repository, changed for every approved difference (G2; moved from M1 to M5 by `docs/20261204-1255_rust-port_M1-tasks.md:26`). They say how to build and run the image and include the FFmpeg GPL note. The repository does not publish images (R15.3).
- After acceptance, a release tag (R15.5).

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
| F1 | M1–M4 are closed and pushed. M5 is the only milestone left | `888f9ec` = `origin/main`; `docs/20261205-1545_rust-port_M4-tasks.md` status DONE |
| F2 | R15.6 code is already ported: the GPU start check runs the `scale_cuda` probe with a 60 s timeout before the listeners start | `src/transcode/probe.rs:43-45,76-92,337-358`; called at `src/engine.rs:372` |
| F3 | The engine handles `SIGINT`, `SIGTERM` and `SIGHUP` itself. So as PID 1 in a container (no init) the signals still work, like Node P11 D4 | `src/engine.rs:648,700-701` |
| F4 | The engine writes the log lines the container test reads (`engine starting`, `http listening`, `rtmp listening`, `config reloaded`) | `src/engine.rs:361,658,688`, `src/reload/mod.rs:247`; BB runs in M1–M4 |
| F5 | This machine can run every container case, the GPU case too: NVIDIA RTX 5060 Ti, Docker with the `nvidia` runtime, host FFmpeg 6.1.1, Chrome | `nvidia-smi -L`, `docker info` |
| F6 | Both GitHub repositories are public, so a CI job can check out the Node repository without a secret | GitHub API: HTTP 200, `visibility: public` |
| F7 | `cargo test` needs the Node repository: it uses the built `dist`, `examples/hook-server`, `tools/port/builder-bridge.mjs` and `test/fixtures` through `NODE_ENGINE_DIR`. So CI must check out the Node repository at a fixed commit, then run `npm ci` and `npm run build`. It also calls the `ffmpeg`, `ffprobe` and `openssl` command-line tools | `tests/helpers/node.rs:1-13`, `tests/helpers/hook_server.rs:13`, `tests/helpers/codec_vectors.rs:18` |
| F8 | The BB tests live in the Node repository (G2). The Node harness branch `rust-port-harness` (`c39eb85`, pushed) starts the Rust binary through `ENGINE_BIN` and the image through `ENGINE_IMAGE`. `container.test.ts` is not changed there yet | `git diff --stat v0.1.0 HEAD` in the Node repository |
| F9 | Only one Rust test needs Docker: `recording_s3` (`#[ignore = "needs Docker"]`). No Rust test needs a GPU or Chrome | `tests/recording_s3.rs:423`; grep of `tests/` |
| F10 | Node's `npm test` (CI, on every push) runs the black-box process tests as well as the unit tests. `npm run test:e2e` (manual workflow) runs every file in `test/e2e/`. Two of them (`playback`, `recording-s3`) test the Node engine in-process, not a binary | `node:package.json:14`, `node:vitest.e2e.config.ts`, `node:test/e2e/recording-s3.test.ts:7`; traceability lines 77-78 |
| F12 | Debian 13 still offers FFmpeg 7.1.5 (`7:7.1.5-0+deb13u1`). This is the build that Node P11 verified with every component the engine uses | `apt-cache policy ffmpeg` in `debian:trixie-slim`; Node external facts T4 |
| F13 | Official Rust images on Debian 13 exist with fixed versions (`rust:<x.y.z>-trixie`) | Docker Hub tag list `library/rust` |
| F14 | The GitHub runner `ubuntu-24.04` comes with Rust 1.100.1 (rustfmt; clippy is not listed), Docker 28, Google Chrome, Node.js 22 and OpenSSL. It has no FFmpeg, so `apt-get install ffmpeg` is needed (6.1.1 on Ubuntu 24.04, the same as this machine). The local toolchain is 1.98.1 | `actions/runner-images` `images/ubuntu/Ubuntu2404-Readme.md`; `rustc --version`; `ffmpeg -version` |
| F16 | The Node workflows passed on GitHub with the same design: `ci` took 2.5–4.3 min and the manual `e2e` 5.5 min (2026-12-01). Before that, a `ci` run failed because golden hashes depended on the machine (Node P11 T1c). The user started the e2e workflow by hand | GitHub API `actions/runs`; `node:docs/media-engine-core_P11-packaging-ci_tasks.md:3,11,13` |
| F17 | Node P11 used only official GitHub actions, at their current major versions (P11 D9). No official action installs Rust. The runner's `rustup` can install a pinned toolchain and components | `node:docs/media-engine-core_P11-packaging-ci_design.md:17`; `actions/setup-rust` returns 404; F14 |
| F18 | Without a token, the public API gives runs, jobs, step names and conclusions, and check-run annotations. Job and run **logs** need authentication (HTTP 403 without it). Starting a `workflow_dispatch` run needs a token | `curl` on `actions/runs`, `actions/runs/<id>/jobs` (200), `actions/jobs/<id>/logs` and `actions/runs/<id>/logs` (403); GitHub REST docs "Create a workflow dispatch event", "Download job logs" |
| F19 | A fine-grained personal access token can be limited to one repository. Starting a workflow needs the repository permission "Actions: write"; reading logs needs "Actions: read". "Actions: write" can also cancel, re-run, enable or disable workflows and delete runs, logs, artifacts and caches. It cannot change code, workflow files or secrets (those are other permissions) | GitHub docs "Permissions required for fine-grained personal access tokens", section "Repository permissions for Actions" |
| F20 | Pushing: SSH to GitHub authenticates as the repository owner on this machine. This repository's `origin` is an HTTPS URL with no credential helper, so a non-interactive HTTPS push cannot authenticate. The Node repository's `origin` is SSH | `ssh -T git@github.com`; `git config --get-regex credential`; `git remote -v` in both repositories |

## 4. Proposed decisions (delegated choices; the user may change any)

| # | Item | Proposal | Reason |
|---|---|---|---|
| P1 | Image | As Node P11 D1–D5 and D13, except for D2: the build stage is an official Rust image on Debian 13 (`cargo build --release --locked`); the runtime stage is `debian:trixie-slim` with Debian's FFmpeg; `/app` holds only the binary; a non-root user with uid 1000. The `.dockerignore` allow-list holds only the build inputs, including the two files of `tests/vectors/` that the binary embeds (list fixed in design) | R15.1 and D2. Building and running on the same Debian release keeps the glibc versions the same. The same `CMD` path and uid keep the Node operations steps (mounts, file modes) valid. The binary embeds `tests/vectors/nodeerr.json` and `status_codes.json` (`src/nodeerr.rs:6`, `src/http/h1.rs:737`) |
| P2 | D2 change in `container.test.ts` (Node repository) | With the design H2 switch (`ENGINE_BIN` set), case 1 expects `/app` to hold only the engine binary instead of `dist` and `package.json`. The other four cases do not change | D3 allows only D2-dependent changes. H2 already names the switch (`docs/20261204-1255_rust-port_design.md:85`) |
| P3 | CI on push / PR to `main` (the Node black-box step depends on U4) | Check out the Node repository at a pinned commit, `npm ci`, `npm run build`, install FFmpeg. Then `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`. Then (U4 (b) only) run the Node black-box process tests (not e2e) with `ENGINE_BIN` = the release binary. Then `docker build` | Node CI runs its black-box process tests on every push (F10), so (b) keeps the same coverage. fmt and clippy are the standing acceptance of every M1–M4 task. A pinned commit stops changes on the Node branch from breaking this CI |
| P4 | Manual e2e workflow | The same setup, `docker build -t <tag>`, then the six BB files of Node `test/e2e/` (`container`, `ertmp-e2e`, `ingest-compat`, `metadata-builder`, `recording-vod`, `transcode-e2e`) one file at a time with `ENGINE_BIN` and `ENGINE_IMAGE`, and `cargo test --test recording_s3 -- --ignored` (the runner has Docker). Not the two Node in-process files (F10) | R15.4. M4-D7 left it to M5 to decide where the Docker test runs. One file at a time because the CPU transcoding cases assert frame rate and bitrate on the 4-vCPU runner (`node:.github/workflows/e2e.yml`) |
| P5 | DF suite in CI | Not in CI. It stays a manual run, as in M1–M4 | Node CI has no DF suite. DF needs both engines and takes a long time |
| P6 | G2 documents | `docs/operations.md` and `docs/metadata-protocol.md`, ported from `node:docs/media-engine-core_operations.md` and `node:docs/metadata-protocol.md`. Changes: D1 (the metric reference leaves out the removed metrics); D2 (container section: no Node.js, `/app` holds the binary, build with Cargo); design R4 / M2-N1 (TLS and rotation sections: RSA keys under 2048 bits and EC P-521 keys fail at start and at reload); every reference to a Node-repository document, example, load tool or test becomes a Node-repository path (pinned per S1), and commands use `ENGINE_BIN` (G2). Behavior text stays the same | G2; R15.3; M1 tasks line 26 ("updated for all approved differences"); C3 |
| P7 | Acceptance (the GitHub runs depend on U1) | (1) BB `e2e/container` 5/5 on this machine, the GPU case in a new container with no CUDA cache. (2) CI `success` on GitHub. The GPU skip reason appears in the `ci` log under U4 (b), and only in the e2e log under U4 (a). (3) The manual e2e workflow `success` once; the user starts it. (4) The documents cover building the image, CPU and GPU runs, the termination grace period, the CUDA cache, the FFmpeg GPL note and every P6 change, and they match the `Dockerfile`. (5) The tag exists on the remote (`git ls-remote --tags origin <tag>`). Then S6 (end regression) and the review. The traceability row R15.1–R15.6 is updated to these checks | Node P11 acceptance (`node:docs/media-engine-core_requirements.md:359`; P11 design V7–V9, `node:docs/media-engine-core_P11-packaging-ci_design.md:33-35`) |

## 5. Questions for the user

| # | Question | Why the user must decide | Recommendation |
|---|---|---|---|
| U1 | Pushes during M5: this repository's `main` (so that CI runs) and the Node repository's `rust-port-harness` branch (P2 test change) | R15.4 is accepted only by runs on GitHub. The rules say: no push unless the user asks | **Decided: yes** (user, 2026-12-05). Each push only after its pre-commit security check passes. This repository is pushed over SSH (F20) by setting `remote.origin.pushurl` to the SSH URL (local git config only; fetch stays HTTPS) |
| U2 | Release tag (R15.5): name and push | A tag that services pin is a release decision | **Decided: `v0.1.0`** (user, 2026-12-05; the same as `Cargo.toml`). Behavior: Node `v0.1.0` minus the approved differences (§5 D1–D2, design R4 / M2-N1). Annotated tag on the accepted commit, pushed after acceptance |
| U4 | How should D2 "CI uses Rust commands instead of `npm test`" be read? Both options need the Node setup for `cargo test` (F7). (a) Node setup, Rust commands (`cargo fmt`, `clippy`, `test`) and the image build; (b) as (a), plus the Node black-box process tests run against the Rust binary (P3) | P3 reads a confirmed requirement (D2), so it needs the user | **Decided: (b)** (user, 2026-12-05). D2 replaces Node's own build and unit tests (`npm test`) with Cargo; the black-box tests stay as the acceptance oracle (C5) |
| U5 | How does the agent start the manual e2e workflow and read the logs itself? (A) A fine-grained token that the user creates: only this repository, only "Actions: read and write", expiry 7 days. The user saves it in a file outside every repository with mode 0600. The agent reads it only as a request header (the value is never printed, logged or committed). The user revokes it after M5. (B) No token: the user starts the run; the agent reads status and conclusions from the public API, and the e2e workflow writes the GPU skip reason as a check-run annotation (`::notice::`), which the public API returns (F18). (C) No token: the e2e workflow also starts on a push to a dedicated branch. This changes R15.4 "started manually" and adds a branch | A credential and its risk are the user's decision. (C) changes a confirmed requirement | **Decided: (A)** (user, 2026-12-05; token created). Before first use the agent checks, without printing the value: the file is outside every repository, owned by the user, mode 0600; an authenticated read of this repository's Actions API returns 200 with an expiry header within 7 days; requests that would fail anyway show the permissions without side effects: a dispatch of a non-existent workflow gives 404 here (Actions write granted) and 403 in another repository (one-repository limit), and creating a ref with an all-zero SHA and reading the secrets key give 403 (no Contents write, no Secrets). (A first check, reading another repository's job logs, was wrong: fine-grained tokens can read every public repository.) **Check passed** 2026-12-05: mode 0600, outside every repository, 200, expiry 2026-12-12 11:26 UTC, 404 / 403 / 403 / 403. A real run is started when `e2e.yml` exists on `main`. Reason for (A): it is the only option where the agent both starts the run and reads the full logs. The risk is limited to F19: if the token leaks within 7 days, someone can start, cancel or delete workflow runs of this public repository, but cannot change code, workflow files or secrets. The pre-commit check already blocks tokens. (B) if you do not want any token. Not (C) |

Not asked: a `README.md`. G2 (confirmed) lists the deliverables without one.

## 6. Possible problems (to handle in design)

None of these changes the scope in §2. They are inputs to the design.
- CI time: Node's limit was 15 min, and Node took 2.5–4.3 min (F16). The Rust CI builds several times: a cold debug build for `cargo test`, clippy, a release build for the BB tests, and another release build inside `docker build`, which the `actions/cache` `target/` cache does not cover. Measure, then set the caches and the limit.
- Toolchain drift: the runner's Rust (1.100.1) and the Rust image tags move ahead of the local 1.98.1 (F13, F14). A newer clippy can add lints, and `-D warnings` then fails CI with no code change. The design pins one toolchain version for CI, the image build and local runs, and installs clippy with `rustup` (F17).
- Machine-dependent tests: Node CI failed once on golden hashes that hold only on one machine (F16). The Rust tests compare with Node on the same machine and the same FFmpeg 6.1.1 (F14), but the first CI run must be checked for tests that depend on this machine.

## 7. Review round 1 (review-agent-fable, read-only): decisions

All findings were checked against their evidence by the main agent before the decision.

| Finding | Decision |
|---|---|
| F-01 `.dockerignore` misses `tests/vectors/` files embedded by the binary | Accepted: P1 (checked `src/nodeerr.rs:6`, `src/http/h1.rs:737`) |
| F-02 no acceptance for the documents and the tag | Accepted: P7 (4), (5); traceability row update |
| F-03 documents must cover every approved difference, including design R4 / M2-N1 | Accepted: S4, P6, §1 (checked M1 tasks line 26, design line 130, M2 addendum lines 32, 39; no other approved difference found) |
| F-04 neither Node document has a saturation rule | Accepted: P6 D1 reworded (grep: no match) |
| F-05 references to Node documents and examples | Accepted: P6 |
| F-06 P7 GPU skip line depends on U4 | Accepted: P7 (2) |
| F-07 `npm run test:e2e` includes two Node in-process files | Accepted: P4 names the six BB files; F10 |
| F-08 F11 line numbers | Moot: F11 removed |
| F-09 F3 / F4 citations | Accepted (checked `src/engine.rs:648,658,688`) |
| F-10 U4 (a) also needs the Node setup | Accepted: U4 |
| F-11 who starts the e2e workflow | Accepted: U1, P7 (3), F16 |
| F-12 R15.3 not mapped | Accepted: S4 |
| F-13 CI time understated | Accepted: §6 |
| F-14 U2 "same behavior" | Accepted: U2 |
| F-15 switch already named by H2 | Accepted: P2 |
| Unnecessary: quoted user sentence; F1 second sentence; F11; F13 / F14 duplicates; F15 and the §6 actions bullet; §6 runner bullet; P1 detail; U3; P7 "3 runs" | Accepted: removed or reduced. The runner reason moved into P4. The repeat count belongs in the tasks |
