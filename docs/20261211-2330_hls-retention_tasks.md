# HLS retention — Tasks

Design: `docs/20261211-2330_hls-retention_design.md` (round 2). Round 2 arrangement after the read-only review (design
§6). Each task is accepted by the main agent before a dependent one starts; each code task is one commit after the
pre-commit security check. Owner `sea` = system-execution-agent. T1 and T4 may run in parallel (different
repositories); T3 and T5 may run in parallel (different owners and files).

| Task | Design | Owner | Depends | Work | Acceptance evidence | Status |
|---|---|---|---|---|---|---|
| T0 | §5 | main agent | user decisions A1, A2, A3, U1 | Requirements H1, H2, H3 updated as decided; design and tasks confirmed | Requirements and design consistent; user confirmation recorded | DONE |
| T1 | DD1, DD2, DD7 (2), (3) | sea | T0 | `hls.windowSec` (parse, default, checks, `to_node_json`); `evict` uses W; `extra_window_segments` removed from `src/` and Rust-side configs; `RenditionState` doc comment; `reload_node.rs` key mapping; V1 tests and the V2 window port. Availability after removal unchanged (3 × TD) in this task | `cargo test --locked` all pass (count); V1 and V2-window test names and results; `grep -rn "extra_window_segments\|extraWindowSegments" src tests config.example.json` matches only the allow-list: the unknown-key test, Node-side JSON literals `"extraWindowSegments": 0`, the `reload_node.rs` mapping; every Node-parity test passes with only the DD7 (2), (3) changes | DONE `88d9eb9` |
| T2 | DD3, DD4, DD5, DD7 (1), (4) | sea | T1 | Deadlines per segment, purge at part events; Node-parity exceptions (1); the `hls_http.rs` grace test rewritten; V2 (a)–(d) tests; V3 unit test | `cargo test --locked` all pass; per V2 case the hand-computed deadline in the test comment and the served / 404 result; V3 peaks 39.0 s and 79.5 s; list of every changed Node-parity assertion with its DD7 item; no change to playlist, master, window or metadata comparisons | DONE `9142c29` |
| T3 | V5 | main agent | T2 | `docs/operations.md` §6, §7; `CHANGELOG.md` unreleased entry | The V5 statements exist and match the T2 code | DONE (this commit) |
| T4 | DD6 | sea | T0 | Node repository (`../neolab-media-engine`): the three E7 files select `windowSec` with `usingEngineBin()`; local commit, no push | Diff of the three files only; Node `src/` unchanged; commit id | DONE (Node repository `f0183df`, local) |
| T5 | V4 | sea | T2, T4 | fmt, clippy, `cargo test`, `ci.yml` black-box list, `e2e.yml` list with the T4 commit | Each command with pass / fail counts; GPU skips named | DONE (all pass; one flaky e2e case, below) |
| T6 | all | review-agent-neon | T3, T5 | Read-only review: the implementation matches the requirements | Findings checked by the main agent; fixes as new tasks | DONE (no High or Medium; 3 Low fixed in the next commit) |
| T7 | U1 | main agent | T6, user approval | Push of the Node commit; pin update in `.github/actions/setup/action.yml` | `ci.yml` green on the new pin; the `e2e.yml` list passes locally at the pinned commit (no dispatch credentials here) | DONE (Node `f0183df` pushed to `main` and `rust-port-harness`; pin updated) |

T5 evidence (2026-12-11): fmt, clippy, fuzz check clean; `cargo test --locked` 1016 passed, 1 ignored (`recording_s3`,
Docker); `ci.yml` list 55 / 55; `e2e.yml` list 21 tests, GPU case ran: `container.test.ts` "encoder cpu" failed once
(hls.js level 1 playback stall, no 404 or fragment load error) and passed when run alone; unrelated to the window or
retention (judged from the log).
T6 (2026-12-11, review-agent-neon): implementation matches H1–H5 and DD1–DD7; Low findings checked and fixed: `longest`
raised only for complete segments, `run_window(extra)` test helper removed, `tests/multitrack.rs` windowSec 516 (TD 12).
T7 (2026-12-12, user approved): pre-push security check of every unpushed commit in both repositories passed.
