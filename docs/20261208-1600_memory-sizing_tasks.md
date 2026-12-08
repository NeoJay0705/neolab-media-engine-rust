# memory-sizing (R2) — Tasks

Design: `docs/20261208-1600_memory-sizing_design.md`. Order: T1 → T2 → T3 → T4. T2 uses the values verified in T1.

| Task | Req | Files | Work | Acceptance | Status |
|---|---|---|---|---|---|
| T1 | R2.3 | `tests/gop2s_profile.rs` (new) | D2 tests (subagent) | All pass; the negative control fails as expected; no file outside the test changed; fmt, clippy, full `cargo test` pass | DONE: 10 tests; worst segment 3.88 s (60 fps, b + c); full suite 993 passed |
| T2 | R2.1, R2.2, R2.3 | `docs/operations.md` | D3 (main agent) | Values equal D1 and T1; rules equal requirements §2 / F3 | DONE: §6 memory rule, §7 keyframe rule and profile, §8 RSS alert |
| T3 | R2.3 | — | D4 end to end on the release binary (main agent) | Expected result of each D4 case | DONE: 2 s GOP all `EXTINF:2.00000`, normal close; extra keyframe at 0.96 s with GOP restart gives 2.93–2.97 s segments, normal close; 250-frame GOP closed with `segment_too_long` |
| T4 | all | — | Read-only review against requirements and design (review-agent-neon), corrections | No open blocker or major | DONE: 1 major (RSS alert at 100 % of the share), 3 minor, 2 nit; all accepted, fixed in T5 |
| T5 | R2.1, R2.3 | `docs/operations.md`, design D1, `tests/gop2s_profile.rs` | T4 corrections: alert below the limit; `partTargetMs` 500 required (500 ms-delta step and jitter combined tests, 600 negative control); discontinuity wait in the effects; D1 bounds | 12 tests pass; full suite 995 passed; re-review without blocker or major | DONE |
