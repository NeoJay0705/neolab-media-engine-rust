# HLS retention — Tasks

Design: `docs/20261211-2330_hls-retention_design.md` (round 1). Each task is accepted by the main agent before a
dependent one starts. Each code task is one commit after the pre-commit security check. Owner `sea` =
system-execution-agent.

| Task | Design | Owner | Depends | Work | Acceptance evidence | Status |
|---|---|---|---|---|---|---|
| T1 | DD1, DD2, DD7 (window part) | sea | design confirmed | `hls.windowSec` parse, default, checks, `to_json`; `evict` uses W; `extra_window_segments` removed from `src/`, `tests/`, `config.example.json`; Rust tests that set the key moved to `windowSec` or dropped where they only covered the extra count; V1, V2 tests. Retention after removal unchanged (3 × TD) in this task | `cargo test --locked` all pass (count); V1 and V2 test names and results; `grep -rn "extra_window_segments\|extraWindowSegments" src tests config.example.json` shows only the unknown-key test; every Node-parity test passes without change to its comparisons | — |
| T2 | DD3, DD4, DD5, DD7 (lookup part) | sea | T1 | Deadlines per segment, purge at part events; Node-parity tests: lookups of segments and parts outside the Rust window taken out of the Node comparison; V3, V4 tests | `cargo test --locked` all pass; V3 cases with the hand-computed deadline per case; V4 max media held per config against 41.5 s and 80 s; list of every changed Node-parity assertion with the reason; no change to playlist, master, init, window or metadata comparisons | — |
| T3 | V6 | main agent | T2 | `docs/operations.md` §6, §7; `CHANGELOG.md` unreleased entry | The V6 statements exist and match the T2 code | — |
| T4 | DD6 | sea | T1 | Node repository (`../neolab-media-engine`): the three E6 files select `windowSec` with `usingEngineBin()`; local commit, no push | Diff of the three files only; Node engine `src/` unchanged; commit id | — |
| T5 | V5 | sea | T2, T3, T4 | fmt, clippy, `cargo test`, `ci.yml` black-box list, `e2e.yml` list with the T4 commit, `recording_s3` | Each command with pass / fail counts; GPU skips named | — |
| T6 | all | review-agent-neon | T5 | Read-only review: the implementation matches the requirements | Findings checked by the main agent; fixes as new tasks | — |
| T7 | U1 | main agent | T5, user approval | Push of the Node commit, pin update in `.github/actions/setup/action.yml` | CI green on the new pin | — |
