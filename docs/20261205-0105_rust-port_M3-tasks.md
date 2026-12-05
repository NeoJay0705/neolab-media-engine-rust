# rust-port — M3 tasks

Status: IN PROGRESS (go by the user, 2026-12-05). Reviewed with the addendum (review-agent-fable round 1, objective 5).

Design: `docs/20261205-0030_rust-port_M3-design.md` (sections cited as "addendum §n"). Shared design, traceability and M1/M2 rules as in `docs/20261204-1255_rust-port_M1-tasks.md` and `docs/20261204-2220_rust-port_M2-tasks.md`. "Node repo" = the Node engine repository, branch `rust-port-harness` from `v0.1.0`.

Before M3-T1 (main agent, documents): traceability §1 notes (codec-config / ertmp-parse golden hashes covered by the bare-pipeline parity; `helpers/e2e.ts` translated for `startFull`), §2 (M1-only enhanced-packet and `transcode.encoder` N6 rows end; M3 RO rows), §3 "verified by"; design §2 tokio feature `process`; design §6.2 RO "(d) child-process stdio and leak assertions"; design §6.3 M3 scenarios and rules T1–T5 (addendum §4.2).

Order: strict chain T1 → T2 → T3 → T4a → T4b → T4c → T5 → T6. T0a (Node repo) runs before or in parallel with T1 and must pass before checkpoint A (T2); T0b (Node repo) runs before T5. Each task is one commit in its repository after the pre-commit security check; nothing is pushed.

Standing acceptance for every Rust task: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` clean, including all earlier tests. RT files keep the Node case names; the task report lists each translated case with its Node line. BB runs use the release binary; a logging `ENGINE_BIN` wrapper must `exec` it. Node-repo tasks keep `git diff v0.1.0 -- src` empty. `fake-ffmpeg.mjs` is used from the Node repo.

| # | Repo | Task | Helpers owned | Acceptance (evidence checked by the main agent) |
|---|---|---|---|---|
| M3-T0a | Node | DF passthrough scenarios (addendum §4.2) | — | Gate Node vs Node identical at 1× and maximum speed, or the scenario changed / removed by a recorded user decision |
| M3-T1 | Rust | Preconditions C2/C3; `flv` in full, `hevc`, `av1`, `srcaudio`; M1-only `flv_m1` enhanced cases removed (`tests/flv_m1.rs:288-420`) | codec-vectors | RT ertmp-parse, codec-config rest, rendition; parser parity with Node (seed and counts) |
| M3-T2 | Rust | `pipeline` in full, `transcode::types` rest, placeholder factory | `startFull`, multitrack, audio-source, fake-transcoder | RT multitrack, audio-source; bare-pipeline parity (hvc1 / av01 fixtures, `ertmp-parse:269` stream, multitrack edge sequences). **Checkpoint A**: DF M1 10 scenarios + M3 passthrough, Node vs Rust identical |
| M3-T3 | Rust | N6 `transcode.encoder` removal (`tests/config_m1_rejections.rs:63-82,104-125`, `tests/main_start.rs:100-111,132-141` changed), `probe`, start check, engine runtime wiring | — | RT transcode-capacity rest, ertmp-connect:46; BB transcode-process V12 cases (lines 80–130) 3× |
| M3-T4a | Rust | `mkv`, `flvreader`, `command` | transcode-media | RT transcode-mkv, transcode-command; mkv bytes / command arguments equal to Node on generated plans |
| M3-T4b | Rust | `session` (addendum PD2–PD5) | — | RT transcode-session including the stdio / leak assertions (socket FDs, child blocking, no extra FD, no zombie, no active timer) |
| M3-T4c | Rust | `transcoder`, engine factory | transcoder-rig, transcoded-audio-rig | RT transcode-transcoder, transcode-audio-config; BB transcode-process (8), ertmp-e2e, transcode-e2e, metadata-builder V7, each 3× |
| M3-T0b | Node | DF transcoded scenarios with rules T1–T5; load-tool text line and README name the engine CPU instead of ELU | — | Gate Node vs Node at 1× identical under T1–T5 (or recorded user decision); load-tool smoke with `ENGINE_BIN` = Node wrapper |
| M3-T5 | both | DF transcoded run Node vs Rust; R5.13 runs (GPU H.264 / HEVC `maxEncoders` 8, CPU H.264 / HEVC, 30 and 60 fps) | — | DF identical under T1–T5; p95 ≤ 500 ms at every admitted step before the stop condition; main agent writes `docs/<date>_rust-port_M3-transcode_report.md` |
| M3-T6 | Rust | Review by review-agent-neon (implementation vs requirements and the addendum), fixes, end regression | — | Findings resolved or decided; earlier acceptance re-run; `cargo test`, M1 BB set, `p7-reload`, `main_proxy`, DF all scenarios with the release binary |

## Progress

| Task | Result | Commit |
|---|---|---|
| M3-T0a | Accepted: S11 E-RTMP avc1 + mp4a (CodedFramesX, ModEx, Metadata), S12 aligned multitrack (OneTrack, ManyTracks), S13 misaligned track removed, S14 closes (HEVC id 12 / hvc1 / av01 `limit_exceeded`, HDR HEVC / AV1 / `colorInfo` `protocol_error`); Node vs Node IDENTICAL at 1×, max, 1× vs max (+3 max repeats); S1–S10 unchanged; negative control detected | Node repo `a7f50d6` |
| M3-T1 | Accepted: C2 held (fmt, clippy, tests); RT ertmp-parse 34 (40 fns), codec-config 54 fns (all rows), rendition 16; parser parity 173,399 comparisons, 0 mismatches (seed `0x5eed0003`), a planted srcaudio change gives 115 mismatches; `cargo test` 763 pass. Pipeline multitrack / source audio keep the M1 behaviour behind `// M3-T2:` markers. Interrupted once by a rate limit; continued after an audit against the Node sources | `094a898` |
| M3-T2 | Accepted: `pipeline` in full, `types` rest, placeholder factory; RT multitrack 12 (15 fns), audio-source 18; bare-pipeline parity 284 runs / 8,446 events, 0 mismatches (seed `0x4d335432`, 3 more seeds), a planted `MAX_HELD_FRAMES` change gives 4 mismatches; `cargo test` 797 pass. **Checkpoint A**: DF Node vs Rust release binary IDENTICAL S1–S9, S11–S14 at max and S10–S14 at 1× | `895d4eb` |
| M3-T3 | Accepted: N6 `transcode.encoder` rejection removed (tests changed); `probe` in full (tokio `process`; probe stdio `/dev/null`, `/dev/null`, socket observed; reap without signal after exit; Node errno / signal names); start check, runtime, metric hooks, `probe.stop()`; RT transcode-capacity 24, ertmp-connect:46; `cargo test` 820 pass; BB transcode-process V12 6 pass / 2 skipped (V9 filtered, real-GPU case skipped: NVIDIA driver/library mismatch after an OS package update at 06:26, needs a reboot before M3-T5) 3× + main agent run, wrapper log 6 Rust starts. Start-check stdout / stderr / exit code equal to Node on 11 failing configs. Encoder cpu/gpu use the placeholder factory until M3-T4c | (next commit) |
