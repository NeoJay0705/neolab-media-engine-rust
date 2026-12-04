# rust-port — M1 tasks

Status: CONFIRMED by the user on 2026-12-04.

Design: `docs/20261204-1255_rust-port_design.md`. Traceability: `docs/20261204-1255_rust-port_traceability.md`.
Order is a strict chain: a task starts only after the previous one passed acceptance. "Node repo" = the Node engine repository, branch `rust-port-harness` from `v0.1.0` (test tooling only, nothing under `src/` changes). Each task is one commit in its repository after the pre-commit security check; nothing is pushed.

Standing acceptance for every Rust task (T3–T9; T4, T5 and T7 are split into a and b): `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` clean, including all tests of earlier tasks. RT files keep the Node case names; the task report lists each translated case with its Node line.

| # | Repo | Task | Acceptance (evidence checked by the main agent) |
|---|---|---|---|
| T1 | Node | H1 `ENGINE_BIN` at every spawn site, H2 D1 switch, H3 load tool (`ENGINE_BIN`, CPU saturation from `engine_process_cpu_seconds_total`, ELU column replaced), H5 playlist-builder bridge | `git diff v0.1.0 -- src` empty; `npm test` passes without `ENGINE_BIN`. With `ENGINE_BIN` = a wrapper that logs each call and runs `node dist/main.js`: the 9 M1 BB files plus the two M1 cases of `recording-process` pass (`npx vitest run <files>`; `npm run test:e2e -- test/e2e/ingest-compat.test.ts`; `npm run test:e2e -- test/e2e/metadata-builder.test.ts -t V1`), the wrapper log shows ≥ 1 call per file, and `grep -rn "dist/main.js" test tools` shows it only in the fallback branch. Load tool: one short capacity step (`--steps 2`) runs without `ENGINE_BIN` and with the wrapper, both reporting CPU utilization. H5 answers one request |
| T2 | Node | H4 differential suite (design §6.3) and the determinism gate | Node vs Node: no difference at 1× and at maximum replay speed for every scenario (or each difference reported); negative control: one side with another `hls.partTargetMs` is reported as a difference |
| T3 | Rust | Scaffold (lib + bin, dependencies, lint config, `LICENSE` Apache-2.0, `config.example.json` copied from Node), `jsfmt` + `nodeerr` with Node-produced vectors, `identity`, `log`, `config` (full schema + N6 rejections), CLI and exit codes of `main` | RT config, log; RO `jsfmt` / `nodeerr` vectors, N6 rejections; `config.example.json` loads; BB `main.test.ts` cases "exits 1 …" (2 cases) with `ENGINE_BIN`; license list of `cargo metadata` within the design §2 allow-list |
| T4a | Rust | Engine event-loop layer (design P3: timers, microtasks, immediates), `tls`, `rtmp` `amf0` / `chunk` / `handshake` (simple + digest) / `errors`, `admission` (hook client), `transcode` `types` / `capacity` / `plan`. Test helpers: stub HTTP hook server | RT amf0, chunk, transcode-plan; Rust tests of the event-loop ordering rules; `tls` error texts identical to Node for unreadable / invalid / mismatched files; license list updated |
| T4b | Rust | `rtmp` `connection` (with the P7 write queue), `server`, `lifecycle`, `sink`, limits, timeouts. Test helpers: engine harness with recording sink, raw RTMP client, Node hook-server subprocess | RT admission (minus NA case), ertmp-connect (M1 cases), rtmp-close, rtmp-lifecycle, rtmp-limits, rtmp-protocol, rtmp-timeouts |
| T5a | Rust | `media` errors, bits, aac, avc, flv (M1 subset), fmp4, timeline, scheduler, cutter. M1 flv rule: an enhanced video header or legacy codec id 12 → `unsupported_video_codec`; an enhanced audio header → `unsupported_audio_codec` (both end as `protocol_error`) | RT timeline, scheduler, cutter; RO flv M1 rule; flv/avc/aac parse results and fmp4 boxes equal to the Node modules on the H.264 fixtures, FFmpeg files and seeded mutations |
| T5b | Rust | `media` rendition, pipeline. Test helpers: pipeline recorder, codec vectors | RT codec-config (M1 cases), media-aac, media-parse, media-pipeline (except lines 326-341, T6), media-timeline-pipeline, media-timing; pipeline event lists (all payload bytes) equal to the Node pipeline for the same tag sequences |
| T6 | Rust | `hls` (store, playlist, waiters), `http` (server, bearer, close). Test helpers: HLS fixture with Producer and fake clock, rendition rig replay | RT hls-http, store-observer, renditions-http, bearer, media-pipeline lines 326-341 |
| T7a | Rust | `events`, `control`, `metadata` (with the P7 write queue for responses), `metrics`. Test helpers: metadata subscriber, Prometheus parser, playlist builder through H5 | RT events, metadata-filter, metadata-hub, metadata-slow, metadata-v2, p5-output, metrics-registry (minus NA case), transcode-capacity (M1 cases); metrics exposition, metadata messages and control responses equal to the Node modules for the same inputs |
| T7b | Rust | `main` wiring (drain, shutdown, signals, SIGHUP ignored) | RO SIGHUP; BB the 9 M1 files and the 2 `recording-process` cases with `ENGINE_BIN` = Rust release binary (same commands as T1) |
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
| T4a | Accepted: 36 cases translated, evloop ordering tests, TLS texts identical to Node (54/54); RSA<2048 / P-521 keys recorded as design R4 | `081fca5` |
| T4b | Accepted: 61 cases translated, 5× stable, P7 write queue (`netsock`) | `89d91fc` |
| T5a | Accepted: 61 cases translated (84 fns), M1 flv rule tested, 16,551 flv/avc/aac and 489 fmp4 comparisons equal to Node | `84673ae` |
| T5b | Accepted: 102 cases translated; pipeline parity with Node 106 runs / 3,495 events equal. `media-parse.test.ts:44` expects `unsupported_video_codec` (M1 flv rule) instead of `malformed_tag` until M3 | `0914944` |
| T6 | Accepted: 61 cases translated, 5× stable; hls store/playlist parity 850,938 comparisons and HTTP parity 291 raw requests equal to Node; own HTTP/1.1 server (design R5) | `e93fd6d` |
| T7a | Accepted: 65 cases translated (68 fns), 5× stable; metrics 2,016 lines, metadata 1,349 comparisons, control 87 requests equal to Node | `5292169` |
| T7b | Accepted: BB 3a (7 files, 38 tests), recording-process lines 95 and 221, e2e ingest-compat and metadata-builder V1 pass 4× with the Rust release binary; RO SIGHUP and start tests; stderr equal to Node for TLS and listen failures; 1 engine thread (+1 tokio blocking thread only for hostname resolution) | `9149d96` |
| T8 | Accepted: Node vs Rust release binary IDENTICAL in all 10 scenarios at 1× and in S1–S9 at max speed (S10 is real-time only) | `9275119` |
| T9 | Accepted: review-agent-neon found 7 (R-01 leak per subscription, R-02 HTTP head flood, R-03 RTMPS flush, R-04 close hooks on write failure, R-05 reason phrases, R-06 request timeout, R-07 handshake timers); all fixed with regression tests that fail before and pass after; T3–T8 acceptance re-run: cargo test, BB, DF 10/10 IDENTICAL | `6cdec36` |
| T10 | Measured: Rust ≈ 2× streams per core (≈ 174–209 vs ≈ 93–100 at CPU 0.8), RSS ≈ equal (−190 MB), lateness p99 lower from 100 streams (higher at ≤ 50, all < 60 ms); report `docs/20261204-2100_rust-port_M1-comparison_report.md`; waiting for the user's go/no-go | (this commit) |
