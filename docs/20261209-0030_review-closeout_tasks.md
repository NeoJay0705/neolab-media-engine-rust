# review-closeout — tasks

Design: `docs/20261209-0030_review-closeout_design.md`. Order is sequential (each task builds on the previous code and
the measurements need a quiet host).

| Task | Design | Owner | Output | Acceptance | Status |
|---|---|---|---|---|---|
| T1 | D1, D2 | system-execution-agent | Pre-admission limit, tests, RSS measurement | Tests of §3 pass; full suite, clippy, fmt; RSS table plain and RTMPS | TODO |
| T2 | D3 | system-execution-agent | `fuzz/` crate, 4 targets, seed generator, CI check | Each target runs 60 s from generated seeds; coverage reaches codec parsers (`rtmp_publish` covers `src/media/hevc.rs`, `av1.rs`, `srcaudio.rs` functions); stable or nightly check step passes | TODO |
| T3 | D3, D4 | system-execution-agent | Fuzz campaign and fixes | Per target ≥ 15 min after the last fix with zero findings; each finding fixed with a regression test; full suite and Node black-box suite pass | TODO |
| T4 | D5, D6, D7 | system-execution-agent | Measurements R3.4, R3.6, R3.10 | Tables per design with raw files | TODO |
| T5 | D8 | main agent | Documentation | Statements present and checked against code | TODO |
| T6 | — | review-agent-neon, main agent | Final review, fixes, lint, pre-push check, push | Review findings dispositioned; pre-push check clean | TODO |
