# rust-port — M1 tasks

Status: CONFIRMED by the user on 2026-12-04.

Design: `docs/20261204-1255_rust-port_design.md`. Traceability: `docs/20261204-1255_rust-port_traceability.md`.
Order is a strict chain: a task starts only after the previous one passed acceptance. "Node repo" = the Node engine repository, branch `rust-port-harness` from `v0.1.0` (test tooling only, nothing under `src/` changes). Each task is one commit in its repository after the pre-commit security check; nothing is pushed.

Standing acceptance for every Rust task (T3–T9; T4 is split into T4a and T4b): `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` clean, including all tests of earlier tasks. RT files keep the Node case names; the task report lists each translated case with its Node line.

| # | Repo | Task | Acceptance (evidence checked by the main agent) |
|---|---|---|---|
| T1 | Node | H1 `ENGINE_BIN` at every spawn site, H2 D1 switch, H3 load tool (`ENGINE_BIN`, CPU saturation from `engine_process_cpu_seconds_total`, ELU column replaced), H5 playlist-builder bridge | `git diff v0.1.0 -- src` empty; `npm test` passes without `ENGINE_BIN`. With `ENGINE_BIN` = a wrapper that logs each call and runs `node dist/main.js`: the 9 M1 BB files plus the two M1 cases of `recording-process` pass (`npx vitest run <files>`; `npm run test:e2e -- test/e2e/ingest-compat.test.ts`; `npm run test:e2e -- test/e2e/metadata-builder.test.ts -t V1`), the wrapper log shows ≥ 1 call per file, and `grep -rn "dist/main.js" test tools` shows it only in the fallback branch. Load tool: one short capacity step (`--steps 2`) runs without `ENGINE_BIN` and with the wrapper, both reporting CPU utilization. H5 answers one request |
| T2 | Node | H4 differential suite (design §6.3) and the determinism gate | Node vs Node: no difference at 1× and at maximum replay speed for every scenario (or each difference reported); negative control: one side with another `hls.partTargetMs` is reported as a difference |
| T3 | Rust | Scaffold (lib + bin, dependencies, lint config, `LICENSE` Apache-2.0, `config.example.json` copied from Node), `jsfmt` + `nodeerr` with Node-produced vectors, `identity`, `log`, `config` (full schema + N6 rejections), CLI and exit codes of `main` | RT config, log; RO `jsfmt` / `nodeerr` vectors, N6 rejections; `config.example.json` loads; BB `main.test.ts` cases "exits 1 …" (2 cases) with `ENGINE_BIN`; license list of `cargo metadata` within the design §2 allow-list |
| T4a | Rust | Engine event-loop layer (design P3: timers, microtasks, immediates), `tls`, `rtmp` `amf0` / `chunk` / `handshake` (simple + digest) / `errors`, `admission` (hook client), `transcode` `types` / `capacity` / `plan`. Test helpers: stub HTTP hook server | RT amf0, chunk, transcode-plan; Rust tests of the event-loop ordering rules; `tls` error texts identical to Node for unreadable / invalid / mismatched files; license list updated |
| T4b | Rust | `rtmp` `connection` (with the P7 write queue), `server`, `lifecycle`, `sink`, limits, timeouts. Test helpers: engine harness with recording sink, raw RTMP client, Node hook-server subprocess | RT admission (minus NA case), ertmp-connect (M1 cases), rtmp-close, rtmp-lifecycle, rtmp-limits, rtmp-protocol, rtmp-timeouts |
| T5 | Rust | `media` H.264 + AAC path (flv, avc, aac, bits, fmp4, timeline, scheduler, cutter, rendition, pipeline). Test helpers: FLV reader, FFmpeg FLV generator, moof parser, codec vectors, pipeline recorder | RT codec-config (M1 cases), cutter, media-aac, media-parse, media-pipeline (except the block at lines 326-341, which moves to T6), media-timeline-pipeline, media-timing, scheduler, timeline; RO enhanced packet → `protocol_error` (the check is in `media/flv`) |
| T6 | Rust | `hls` (store, playlist, waiters), `http` (server, bearer, close). Test helpers: HLS fixture with Producer and fake clock, rendition rig replay | RT hls-http, store-observer, renditions-http, bearer, media-pipeline lines 326-341 |
| T7 | Rust | `events`, `control`, `metadata` (with the P7 write queue for responses), `metrics`, `main` wiring (drain, shutdown, signals, SIGHUP ignored). Test helpers: metadata subscriber, Prometheus parser, full in-process stack | RT events, metadata-filter, metadata-hub, metadata-slow, metadata-v2, p5-output, metrics-registry (minus NA case), transcode-capacity (M1 cases); RO SIGHUP; BB the 9 M1 files and the 2 `recording-process` cases with `ENGINE_BIN` = Rust release binary (same commands as T1) |
| T8 | both | Differential run Node vs Rust (design §6.3) | No difference beyond the §6.3 normalization in every scenario |
| T9 | Rust | Review by review-agent-neon (implementation vs requirements and design), fixes | Findings resolved or decided; T3–T8 acceptance re-run after fixes |
| T10 | both | M1 comparison measurement (design §6.4) | Both engines measured in one session with the same `--steps`; results contain per-step CPU utilization, RSS, lateness p50/p99 and capacity with step size; the main agent writes `docs/<date>_rust-port_M1-comparison_report.md`; user go/no-go |

Not in M1: the operations and metadata-protocol documents (G2) are added in M5, updated for all approved differences.

## Progress

| Task | Result | Commit |
|---|---|---|
| T1 | Accepted: `npm test` 60 files / 892 tests pass; 9 M1 BB files + 2 cases pass through an `ENGINE_BIN` wrapper (≥ 1 call each); load tool smoke passes in both modes | Node repo `ab129fd` |
| T2 | Accepted: determinism gate passed — Node vs Node identical at 1× (10/10), at max (9/9, S10 real-time only) and 1× vs max (9/9); negative control detected | Node repo `90240f0` |
| T3 | Accepted: 92 Rust tests (59 translated cases), 9569 jsfmt vectors, stderr byte-identical to Node for an invalid config, BB `main` "exits 1" cases pass, licenses within the allow-list | `119e7cc` |
