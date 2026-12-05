# rust-port — M3 design addendum (E-RTMP, HEVC/AV1, non-AAC audio, multitrack, ABR, FFmpeg transcoding)

Status: CONFIRMED (user go, 2026-12-05; round 4: the user delegated every choice except requirement conflicts and cost, none remains; M3-C1 accepted by the user, M3-C2 decided, §0.2).
History: round 1 asked Q1–Q3. Round 2: the user delegated every choice except requirement conflicts and cost; Q1–Q2 decided, M3-C1 accepted by the user. Round 3 applies the read-only review by review-agent-fable (findings F-01–F-21, all accepted after checking, §7). Round 4: M3-C2 re-checked against S4 and decided (not a deviation). Round 5 (M3-T6): rule T2a added after S17 differed Node vs Rust in 3 of 7 runs and Node's own placement of one AAC frame varied between runs; the user delegated the decision, decided on the reasons of M3-C2 (S4 cannot require what Node does not repeat).
Base: requirements `docs/20261204-1158_rust-port_requirements.md` §6 M3 (CONFIRMED; M3 adds no requirement); design `docs/20261204-1255_rust-port_design.md` (P1–P7, N1–N6, R4 apply unchanged); traceability `docs/20261204-1255_rust-port_traceability.md`; M2 addendum `docs/20261204-2135_rust-port_M2-design.md`.
`node:` paths are relative to the Node engine repository at tag `v0.1.0`. The Node behavior is Node phase P9 (`node:docs/media-engine-core_P9-abr-ertmp_design.md`, cited as "P9 Dn") plus the P11 start check (`node:src/transcode/probe.ts:9-13`).

## 0. Preconditions and decisions

| # | Item | State |
|---|---|---|
| C1 | M2 complete | yes, `38d6dc9` |
| C2 | M2 acceptance still holds at the M3 start commit (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`) | checked in M3-T1 |
| C3 | `$NODE_ENGINE_DIR/dist` built from `v0.1.0` (parity checks) | checked in M3-T1 |

### 0.1 What M3 is (plain words)

After M3 the Rust engine accepts and produces what Node P9 does:
- Enhanced RTMP (E-RTMP v2) from newer encoders: H.264, HEVC and AV1 video (HEVC also as legacy FLV codec id 12); HDR closes the connection (Node R3.17, R3.20, R3.21).
- Multitrack input (encoder-side ABR, for example OBS "Enhanced Broadcasting"): each video track is one rendition (R3.19).
- Server-side ABR through an FFmpeg child process (CPU libx264 or NVIDIA GPU): the hook's `transcode` list gives lower renditions; a non-H.264 source gets an H.264 compatibility rendition; Opus / FLAC / AC-3 become AAC; capacity is counted at T1/T2; a failed FFmpeg restarts and the missing time is a gap (R3.18, R4.6, R4.8, R5.9–R5.15).
- Acceptance (requirements §6): BB `transcode-process`, `e2e/ertmp-e2e`, `e2e/transcode-e2e`, `e2e/metadata-builder` V7; R5.13 (transcoded part ≤ 0.5 s p95 after the source part) on the Rust engine with the Node transcoding load tool.

### 0.2 Decisions

| # | Decision | Reason (first principles) | Asked |
|---|---|---|---|
| Q1 | **No release split.** M3 stays one milestone; stage A (E-RTMP, multitrack, source-audio parsing) and stage B (transcoding) with a checkpoint after A | Splitting changes requirements §6 and adds one full regression round; no requirement asks for an earlier E-RTMP release | no |
| Q2 | R5.13 on the **Rust engine only, `gpu` and `cpu`** (runs in §4); no Node-vs-Rust transcoding measurement | R5.13 holds "at the configured transcoding capacity" for every supported encoder (R5.14); requirements §7 asks for Node-vs-Rust in M1 only; capacity is FFmpeg's (F4). Cost: machine time only | no |
| M3-C1 | Differential suite extended to M3 inputs (§4.2) | Only an engine-level comparison checks the new wiring (connection → pipeline → transcoder → followers → store → HTTP / metadata) against Node (C3); module parity covers parsers and FFmpeg input only | **Accepted** (user, 2026-12-05) |
| M3-C2 | Comparison rules for transcoded scenarios (§4.2 rules T1–T5) | They apply S4 and are not deviations: S4's last item concerns Rust behavior that differs from Node, while T1–T5 only say how outputs are compared that Node itself does not repeat between two runs. T2 / T3 are S4's "transcoded renditions: same segment boundaries, timestamps and structure; bytes may differ" (values computed from those bytes differ with them); T4 treats the cross-rendition `ver` order, which follows FFmpeg output timing, under S4's "normalizing identifiers and times"; T5 classes a rendition carrying FFmpeg's AAC as transcoded. A Node-vs-Node difference beyond T1–T5 still goes to the user (design §6.3) | no (decided round 4) |
| M3-D1 | Child processes through `tokio::process` (tokio feature `process` added to design §2; same crate and license, no new dependency): async `wait`, `start_kill` is a no-op after the reap, `pre_exec` for the FD placement | Review F-17, F-06: reaping and "no signal after reap" come with it; one SIGCHLD handler on the engine thread, no extra thread (N3) | no |

## 1. Verified facts (2026-12-05)

| # | Fact | Evidence |
|---|---|---|
| F1 | Node source still to port ≈ 2.6k lines (≈ 30 % of M1): `transcode/` `mkv`, `flvreader`, `command`, `session`, `transcoder`, `probe`, the rest of `types` (`TranscoderHost`, `Transcoder`, `TranscoderFactory`) and `index`; `media/` `hevc`, `av1`, `srcaudio`; the E-RTMP parts of `flv`, the multitrack / source-audio / transcoder parts of `pipeline`; start check and probe stop in `main`. Test helpers ≈ 1.2k lines (§6) | `wc -l`; `// M3:` markers in `src/media/flv.rs`, `src/media/pipeline.rs`, `src/engine.rs`, `src/config.rs:569`; `src/transcode/types.rs:1-6` |
| F2 | Already ported in M1 in full (design P1): `scheduler`, `rendition` (delayed followers, outage, gaps), `hls` (renditions, `master.m3u8`, gaps), metadata v2, `transcode` `capacity` / `plan`, fMP4 `hvc1` / `av01` sample entries, the connect `_result` including the `encoder ≠ none` audio map, the transcoding metrics (gauges, failure / restart counters, `limit` following the probe state) | `src/media/rendition.rs:338,443`, `src/media/fmp4.rs:220-221`, `src/rtmp/connection.rs:773-799`, `src/metrics/engine.rs:260-277,419-423`, `src/transcode/capacity.rs:28-29,45` |
| F3 | RT to translate: audio-source 18, codec-config rest, ertmp-connect 1 (line 46), ertmp-parse 34, multitrack 12, rendition 16, transcode-audio-config 5, transcode-capacity rest, transcode-command 13, transcode-mkv 7, transcode-session 12 (fake FFmpeg `node:test/helpers/fake-ffmpeg.mjs`), transcode-transcoder 16 (≈ 170 cases). Golden hashes (requirements F2) of M3 cases: 4 in codec-config (lines 139, 190, 385, 400: avc1 / hvc1 / av01 fMP4 output, HDR through the pipeline) and 2 in ertmp-parse (lines 244, 269); dropped and covered by the pipeline parity of §4 | `node:test/golden/v5-hashes.json`; traceability §1 |
| F4 | With `encoder: none`, Node closes single-track HEVC / AV1 with `limit_exceeded` at T2 (compat needs one encoder, capacity 0) and Opus / FLAC / AC-3 with `protocol_error` (pipeline checks `node:src/media/pipeline.ts:413,443,452`). Stage A output equals Node with `encoder: none` | `node:src/media/pipeline.ts:216-238`, `node:src/transcode/plan.ts:64-74`, `node:src/rtmp/connection.ts:554` |
| F5 | All M3 BB tests use `encoder: cpu`; none needs a GPU, except one real-GPU case that is skipped without NVENC (it runs on this machine) | `node:test/e2e/ertmp-e2e.test.ts:23`, `transcode-e2e.test.ts:21`, `metadata-builder.test.ts:164`, `transcode-process.test.ts:79-130` |
| F6 | This machine: FFmpeg 6.1.1 (the version of Node P9), `libx264`, `h264_nvenc`, `libx265`, `libaom-av1`, `libopus`, `flac`, `ac3`; GeForce RTX 5060 Ti, driver 580; Chrome | `ffmpeg -version`, `-encoders`, `nvidia-smi` |
| F7 | The Node transcoding load tool runs with `ENGINE_BIN` and already reports the engine CPU from `engine_process_cpu_seconds_total`; the D1-removed ELU metrics read as 0 (`engine_elu` = `null`), no stop rule uses ELU | `node:tools/loadtest/transcode-run.mjs:85,97-98,590-591,603-614,693` |
| F8 | Node child-process `"pipe"` stdio are UNIX stream socketpairs (Node 22: `/proc/<child>/fd/{0,2,3,4}` → `socket:[…]`), buffer 212,992 bytes here; ≈ 114 KiB are accepted before `writableLength > 0`. The input-backlog rule reads `stdin.writableLength` (`node:src/transcode/session.ts:245`) | runs on 2026-12-05 |
| F9 | Outputs are child FDs 3…N, N ≤ 12 (8 ladder + compat + audio); Rust `std::process::Command` has no extra-FD option | `node:src/transcode/session.ts:124,278`, `command.ts:56,129`, `node:src/admission/hook.ts:24` |
| F10 | Node `close` of a child = process exit **and** every stdio stream ended; order `… output ends → stderr end → exit → stdin close → close`. `onClose` decides `done` vs `exit … (an output was cut off)` | `node:src/transcode/session.ts:126,330-343`; run on 2026-12-05 |

## 2. Scope (module map)

| Rust module | Node source | M3 change |
|---|---|---|
| `media::flv` | `flv.ts` | Remove the M1 rule; E-RTMP video (P9 D1), audio incl. Opus / FLAC / AC-3 (D2, D18), Multitrack split (D11), ModEx, Metadata `colorInfo` (D5) — ported once, in full |
| `media::hevc`, `media::av1`, `media::srcaudio` (new) | same | Full |
| `media::pipeline` | `pipeline.ts` | Full: multitrack tracks and removal, source audio, transcoded-audio mode, `transcoder` factory call at T2, close order |
| `transcode::types` (rest), `mkv`, `flvreader`, `command`, `session`, `transcoder`, `probe` (new); `transcode` index | same | Full |
| `config` | — | Remove the N6 start rejection of `transcode.encoder` |
| `engine` (main) | `main.ts` | `checkEncoderAtStart` (log `transcode encoder check failed`, exit 1), runtime probe and factory, failure / restart hooks into the existing metrics, `probe.stop()` at shutdown |

## 3. Port details

- PD1 FFmpeg contract (S2): `command` builds Node's argument list byte for byte; `mkv` writes the same bytes; probe arguments and timeouts are Node's (`PROBE_TIMEOUT_MS` 10 s, start 60 s). FFmpeg is a direct child of the engine (`pgrep -P` in `node:test/helpers/transcode-e2e.ts:167`).
- PD2 Child stdio (F8, F9). Socketpairs are chosen so that the backlog point stays comparable with Node and the P9 report (runtime behavior, S3 does not require it):
  - Session: stdin, stderr and every output are `socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC)`; stdout `/dev/null`. Probe: stdin and stdout `/dev/null`, stderr a socketpair (`node:src/transcode/probe.ts:53`).
  - Child ends are blocking; only the parent ends are set non-blocking.
  - Before spawn every child end is moved to an FD ≥ 3 + N (`F_DUPFD_CLOEXEC`); `pre_exec` then only `dup2`s them to 0, 2, 3…3+N−1 (async-signal-safe calls only), so no target overwrites a source and `dup2` always clears `CLOEXEC`.
  - The parent closes its copies of the child ends right after spawn.
- PD3 Engine-thread I/O and lifetime (N1, N3, M3-D1):
  - Parent ends driven by tokio on the engine thread; each stdio data / end / error and the close are top-level callbacks (P3).
  - `onClose` runs once, after the exit status is known **and** stderr and every output reached EOF or error **and** stdin is closed (Node `close`, F10).
  - Stdin uses a user-space write queue with a byte count and a **synchronous first write attempt** (as `src/netsock.rs:5`, libuv), so `written − writableLength` has Node's meaning and a burst of measured frames is not counted as backlog.
  - Every child is reaped, also after `close()` / `fail()`; no signal is sent after the reap; parent ends, stdin queue and timers of a dead session are released.
- PD4 Timers (P3): check interval `max(50, min(500, floor(stallTimeoutMs / 4)))`, `endGraceMs` 5 s, SIGTERM → SIGKILL after 2 s, the 1 s `stdin_error` timer (`node:src/transcode/session.ts:315`), the probe timeout and the GPU probe interval are engine timers in Node order. The restart back-off is **not** a timer: it is the timestamp `notBefore`, compared with the injected `now` at the next scheduler `start` (`node:src/transcode/transcoder.ts:142,254,546`). Node's `unref` has no counterpart: the engine ends by an explicit exit.
- PD5 Texts that tests or logs read: errno code names (`nodeerr`); `spawn_error` detail `spawn <path> <CODE>`; Node signal names (`SIGKILL`, `SIGTERM`, …) in `exit` and probe details (`node:test/e2e/transcode-e2e.test.ts:196`, `node:test/transcode-session.test.ts:137`); probe `cannot run <path>: <code>`.
- PD6 Stage A ends with `encoder: none` still the only accepted value (N6 rejection kept until M3-T3).

## 4. Verification

Each item is kept only because removing it leaves a requirement or C3 unverified, or requirements §6 names it.

| Check | Method | Task | Why it cannot be dropped |
|---|---|---|---|
| RT files of F3 | RT | T1–T4c | Node expected values for every P9 rule |
| Parser parity with the live Node modules: `flv` (E-RTMP video / audio / multitrack), `hevc`, `av1`, `srcaudio` on FFmpeg-made samples and seeded mutations; seed and counts reported | RO | T1 | Byte edges outside the RT cases (M1-T5a method). `flvreader` is not mutated: its input is FFmpeg's own output, covered by RT session / mkv and the transcoded DF |
| Bare-pipeline event parity with the live Node pipeline (no `transcode` dependency, as the Node tests): the hvc1 / av01 fixture streams, the `ertmp-parse:269` stream, multitrack sequences DF cannot produce (held frames, track wrap, track removal at limits) | RO | T2 | Replaces the 6 dropped golden hashes (F3); AV1 passthrough output is compared with Node nowhere else |
| `mkv` bytes and `command` argument lists equal to the live Node modules on generated plans (ladder sizes, cpu / gpu, frame-rate caps, audio codecs) | RO | T4a | S2 FFmpeg contract; the RT cases cover about 20 inputs |
| Inside the RT transcode-session rig: child FD types (socket), child `O_NONBLOCK` clear, no child FD beyond those the test process had at start; after done / failed / closed: no zombie, no extra open FD, no active engine timer | RO | T4b | PD2 / PD3; leaks per restart in an unlimited restart loop (R5.15) are invisible to every functional test |
| BB `transcode-process` (V12 cases in T3, all 8 in T4c), `e2e/ertmp-e2e`, `e2e/transcode-e2e`, `e2e/metadata-builder` V7, each 3× (FFmpeg timing). A logging `ENGINE_BIN` wrapper must `exec` the binary (`pgrep -P`) | BB | T3, T4c | Named by requirements §6 M3 |
| DF M3 scenarios (§4.2) | DF | T2 (passthrough), T5 (transcoded) | M3-C1 |
| R5.13 runs: GPU H.264 and HEVC (`maxEncoders` 8), CPU H.264 and HEVC, at 30 and 60 fps as in P9. Criterion: p95 ≤ 500 ms at every admitted step before the tool's stop condition; the capacity step is reported next to the P9 figure | load | T5 | Named by requirements §6 M3 |
| Regression: checkpoint A (end of T2) runs `cargo test` and DF M1 10 scenarios + M3 passthrough; the end (T6) runs `cargo test`, the M1 BB set, `p7-reload`, `main_proxy`, DF all scenarios, with the release binary | BB, DF | T2, T6 | Stage A rewrites the M1 hot path (`flv`, `pipeline`); stage B changes the start path |

Not done: no Node-vs-Rust capacity comparison (Q2); no DF for FFmpeg failures (timing-dependent; BB `transcode-e2e` V10-4, V10-10); the P9 load runs `--max-encoders 9` and passthrough (they do not verify R5.13).

### 4.2 DF scenarios

- Passthrough, byte-identical (design §6.3 rules, gate at 1× and maximum speed): E-RTMP `avc1` + `mp4a`; multitrack (two aligned tracks; a misaligned track removed); one close-only scenario with legacy HEVC id 12, `hvc1` and `av01` under `encoder: none` (`limit_exceeded`), HDR HEVC, HDR AV1 and an E-RTMP Metadata `colorInfo` HDR session (traceability R3.21).
- Transcoded (`encoder: cpu`, gate at 1×): H.264 + 480/360 ladder; HEVC + compat; AV1 + compat; Opus source. Each ends after 2 s without input before unpublish.
- S4 rules for transcoded scenarios (M3-C2, decided):
  - T1 Source rendition with source AAC: byte-identical as passthrough.
  - T2 Transcoded renditions: equal moof structure (sample count, DTS, durations, key flags) and equal segment / part boundaries; init boxes equal except the codec configuration record.
    - T2a (round 5) Audio in a structure-compared rendition is compared as one sequence over the rendition (sample count, DTS, durations, flags), not per part or segment: which object gets an audio frame next to a cut follows the arrival order of source audio and FFmpeg output (about 1 ms apart in S17), and Node itself places it differently between runs. Video samples stay compared per object.
  - T3 Values derived from transcoded bytes (`bytes`, `bitrate`, `BANDWIDTH`, byte ranges) are compared only where the bytes are equal, otherwise normalized.
  - T4 Metadata is compared per rendition (message sequence per rendition); `ver` is dropped (its order across renditions follows FFmpeg output timing).
  - T5 With transcoded audio (Opus) every rendition, including the source, is compared by T2–T4 (the source carries FFmpeg's AAC; its first segment waits for the AAC configuration).
- Gate first (Node vs Node). A scenario that still differs Node vs Node is changed or removed by a recorded user decision before use.

## 5. Risks

- RK1 Child process handling (FD placement, `close` semantics, reaping): PD2 / PD3 and the stdio / leak assertions in the session rig.
- RK2 FFmpeg-timing flakiness in BB: 3× runs; a failure is analysed, not re-run away.
- RK3 Transcoded DF not deterministic even Node vs Node: rules T1–T5 and the gate.
- RK4 Size ≈ 30 % of M1 plus ≈ 1.2k helper lines: ten tasks with their own acceptance.

## 6. Proposed tasks (draft; moved to `docs/<date>_rust-port_M3-tasks.md` when confirmed)

Before M3-T1 (main agent, documents): traceability (§1 notes for codec-config / ertmp-parse golden hashes and `helpers/e2e.ts` now translated for `startFull`; §2 M1-only rows end; M3 RO rows; §3 "verified by"); design §2 tokio feature `process`; design §6.2 RO definition "(d) child-process stdio and leak assertions"; design §6.3 M3 scenarios and rules T1–T5; tasks file.
Standing acceptance for every Rust task as in M1 / M2 (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` clean including earlier tests; RT files keep the Node case names, the report lists each case with its Node line). One commit per task after the pre-commit security check. Node-repository tasks commit on `rust-port-harness` (`git diff v0.1.0 -- src` stays empty). Order: strict chain T1 → T2 → T3 → T4a → T4b → T4c → T5 → T6; T0a (other repository) runs before or in parallel with T1 and must pass before checkpoint A; T0b before T5. `fake-ffmpeg.mjs` is used from the Node repository (`SessionOptions.env` ported for it).

| # | Stage | Task | Helpers owned | Acceptance (evidence checked by the main agent) |
|---|---|---|---|---|
| M3-T0a | Node repo | DF passthrough scenarios of §4.2 | — | Gate Node vs Node identical at 1× and maximum speed, or the scenario changed / removed by a recorded user decision |
| M3-T1 | A | C2/C3; `flv` in full, `hevc`, `av1`, `srcaudio`; M1-only `flv_m1` enhanced cases removed (`tests/flv_m1.rs:288-420`) | codec-vectors | RT ertmp-parse, codec-config rest, rendition; parser parity |
| M3-T2 | A | `pipeline` in full, `types` rest, placeholder factory | `startFull` (`helpers/e2e.ts`), multitrack, audio-source, fake-transcoder | RT multitrack, audio-source; bare-pipeline parity. **Checkpoint A**: `cargo test`; DF M1 10 scenarios + M3 passthrough, Node vs Rust identical |
| M3-T3 | B | N6 `transcode.encoder` removal (tests `config_m1_rejections.rs:63-82,104-125`, `main_start.rs:100-111,132-141` changed), `probe`, start check, engine runtime wiring | — | RT transcode-capacity rest, ertmp-connect:46; BB transcode-process V12 cases (lines 80–130) 3× |
| M3-T4a | B | `mkv`, `flvreader`, `command` | transcode-media | RT transcode-mkv, transcode-command; mkv / command parity |
| M3-T4b | B | `session` (PD2–PD5) | — | RT transcode-session incl. the stdio / leak assertions |
| M3-T4c | B | `transcoder`, engine factory | transcoder-rig, transcoded-audio-rig | RT transcode-transcoder, transcode-audio-config; BB transcode-process (all 8), ertmp-e2e, transcode-e2e, metadata-builder V7, each 3× through an `exec` wrapper |
| M3-T0b | Node repo | DF transcoded scenarios and rules T1–T5; load tool: the text line and README name the engine CPU instead of ELU (`transcode-run.mjs:693`) | — | Gate Node vs Node at 1× identical under T1–T5 (or recorded user decision); load-tool smoke with `ENGINE_BIN` = Node wrapper |
| M3-T5 | B | DF transcoded run Node vs Rust; R5.13 runs (§4) | — | DF identical under T1–T5; load results; main agent writes `docs/<date>_rust-port_M3-transcode_report.md` (criterion of §4) |
| M3-T6 | — | Review by review-agent-neon (implementation vs requirements and this addendum), fixes, end regression (§4) | — | Findings resolved or decided; earlier acceptance re-run |

## 7. Review round 1 (review-agent-fable, read-only) — decisions

| Finding | Decision |
|---|---|
| F-01 T3 cannot pass its acceptance (helpers / factory in T4) | Accepted: task chain rebuilt (§6) |
| F-02 `srcaudio` needed by `flv` | Accepted: `srcaudio` in T1, source-audio pipeline paths in T2 |
| F-03 Node `close` semantics | Accepted: F10, PD3 (checked `node:src/transcode/session.ts:330-343`) |
| F-04 signal names read by BB | Accepted: PD5 (checked `node:test/e2e/transcode-e2e.test.ts:196`) |
| F-05 FD placement, blocking child ends, parent close, probe stdio | Accepted: PD2 |
| F-06 reaping and leaks | Accepted: PD3, M3-D1, session-rig assertions |
| F-07 6 golden hashes in M3 cases | Accepted: F3 corrected, bare-pipeline parity (checked `v5-hashes.json`) |
| F-08 transcoded comparison under-defined | Accepted: §4.2 rules T1–T5, AV1 + compat added; M3-C2 decided in round 4 (rules apply S4, not a deviation) |
| F-09 helpers without owner | Accepted: §6 helper column, traceability note |
| F-10 T4 too large | Accepted: T4a / T4b / T4c |
| F-11 M1-only tests and document updates | Accepted: T1, T3, §6 preamble |
| F-12 `types` rest, metrics already present | Accepted: F1, F2, §2 |
| F-13 back-off is `notBefore`, `stdin_error` timer | Accepted: PD4 (checked `transcoder.ts:142,254,546`) |
| F-14 stdio check scope | Accepted: merged into the session rig; reason in PD2 |
| F-15 load-tool change not needed for R5.13 | Accepted: reduced to the text line and README in T0b |
| F-16 unnecessary parity / scenario overlap | Accepted: `flvreader` mutations dropped, closes merged, `colorInfo` added, pipeline parity scoped |
| F-17 `tokio::process` vs own SIGCHLD | Accepted: M3-D1 |
| F-18 synchronous first write | Accepted: PD3 |
| F-19 R5.13 run list and criterion | Accepted: §4 |
| F-20 split T0, checkable acceptance | Accepted: T0a / T0b, "recorded user decision" |
| F-21 `exec` wrapper; M1 DF at checkpoint A | Accepted: §4, §6 (checked `helpers/transcode-e2e.ts:167`) |
