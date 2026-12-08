# review-closeout — tasks

Design: `docs/20261209-0030_review-closeout_design.md`. Order is sequential (each task builds on the previous code and
the measurements need a quiet host).

| Task | Design | Owner | Output | Acceptance | Status |
|---|---|---|---|---|---|
| T1 | D1, D2 | system-execution-agent | Pre-admission limit, tests, RSS measurement | Tests of §3 pass; full suite, clippy, fmt; RSS table plain and RTMPS | DONE `95eb964` |
| T2 | D3 | system-execution-agent | `fuzz/` crate, 4 targets, seed generator, CI check | Each target runs 60 s from generated seeds; coverage reaches codec parsers (`rtmp_publish` covers `src/media/hevc.rs`, `av1.rs`, `srcaudio.rs` functions); stable or nightly check step passes | DONE `77ef921` |
| T3 | D3, D4 | system-execution-agent | Fuzz campaign and fixes | Per target ≥ 15 min after the last fix with zero findings; each finding fixed with a regression test; full suite and Node black-box suite pass | DONE: 2 rounds × 15 min, all targets and modes, 0 findings, no fix needed; a deliberate panic probe was detected (then reverted) |
| T4 | D5, D6, D7 | system-execution-agent | Measurements R3.4, R3.6, R3.10 | Tables per design with raw files | DONE: results in `docs/20261208-1800_capacity-sizing_report.md` §9 |
| T5 | D8 | main agent | Documentation | Statements present and checked against code | DONE |
| T6 | — | review-agent-neon, main agent | Final review, fixes, lint, pre-push check, push | Review findings dispositioned; pre-push check clean | DONE: review record below |

## Final review record (review-agent-neon, read-only, 2026-12-09)

Code (R3.1, R3.2), tests and hygiene: no findings. Documentation findings, all accepted and fixed:

| # | Finding | Disposition |
|---|---|---|
| 1 | The `closed` event has no `detail`; only the `connection closed` log line has it (`docs/operations.md` §6, §8) | Accepted: text names the log line |
| 2 | C-3 text: after the listeners close, later requests fail to connect; only held requests get 404 | Accepted: §3 reworded |
| 3 | Failed TLS handshakes are logged at `debug` | Accepted: §10 and capacity report §9 |
| 4 | Pre-admission worst case misses one unparsed chunk of up to 64 KiB after a chunk-size raise | Accepted: §6 term about 200 KB per connection, capacity report §9 |
| 5 | `recording: index dropped` is also logged for non-final indexes | Accepted: alert on `"final": true` |

