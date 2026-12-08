# memory-sizing (R2) — Design

Status: DONE (all tasks accepted, 2026-12-08). Requirements: `docs/20261208-1500_memory-sizing_requirements.md` (CONFIRMED).
No engine code changes (R2.4); the work is one test file, `docs/operations.md`, and an end-to-end check of the release binary.

## D1 GOP 2 s profile (R2.3)

| Key | Profile | Default |
|---|---|---|
| `hls.maxSegmentDurationSec` (TD) | 4 | 12 |
| `hls.segmentTargetMs` | 1000 | 2000 |
| `rtmp.timestampJumpMs` | 900 | `min(5000, TD × 500)` |
| `hls.partTargetMs` | 500 (kept; required) | 500 |

All other keys stay at their defaults (`timestampToleranceMs` 100, `holdTimeoutMs` = 3 × TD = 12 s, `extraWindowSegments` 0). Config
constraints: `partTargetMs` ≤ `segmentTargetMs` (500 ≤ 1000), TD ≥ `segmentTargetMs` / 1000, tolerance (100) <
`timestampJumpMs` < TD × 1000 (`src/config.rs:1026-1033,1068`).

Bound, with cut threshold T = `segmentTargetMs` − f/2 (f = frame duration) and the close rule of requirements F3:
- (a) Periodic 2 s keyframes, ± 1 frame: every keyframe is ≥ T after the segment start, so segments are 2 s ± 2f.
- (b) Extra keyframe at x in a GOP: x ≥ T cuts. x < T does not cut; the next keyframe comes at 2000 (period kept) or x + 2000 ± f
  (GOP restarted, as x264 does after an IDR). Worst segment < T + 2000 + f = 3000 + f/2.
- (c) Forward step ≤ 900 ms inside a segment lengthens it by at most 900 ms. The worst of (b) and (c) together is
  3000 + f/2 + 900 < 4000 for f ≤ 100 ms (≥ 10 fps), so each case alone and their combination stay below TD.
- A step > 900 ms starts a discontinuity; the timeline inserts `range_gap_ms` = `partTargetMs` (`src/media/timeline.rs:186`,
  `src/media/pipeline.rs:344`), so the wait checked at `scheduler.rs:307` is at most 500 + 2000 + 2f < 4000.
- A frame-to-frame gap ≤ `partTargetMs` counts as the frame duration (`scheduler.rs:262-267`), so a forward step below 500 ms
  on the last frame before the ending keyframe adds up to twice its size: worst x + 2000 + (500 − f) + 500 < 4000 − 1.5f. The profile
  therefore keeps `partTargetMs` at 500; a larger value (allowed up to `segmentTargetMs`) breaks the bound (review T4, finding 2).

Why `segmentTargetMs` 1000 and not 2000: with 2000, T ≈ 2000 − f/2, so a keyframe 1 frame early does not cut and the next
segment is ≈ 4000 + f, which is closed (the requirements review, finding 1). With 1000, a clean 2 s GOP still gives 2 s
segments and the same memory (requirements §2). Effect: encoders with a 1 s GOP give 1 s segments (more playlist lines);
steps of 0.9–5 s become discontinuities instead of gaps.

Why 900 and not the default 2000: 2000 + the (b) worst case exceeds TD.

## D2 Tests (R2.3 acceptance) — `tests/gop2s_profile.rs`

Scheduler level (`SchedulerConfig` with the profile in 90 kHz ticks, as `src/media/pipeline.rs:273-275`), frame rates 10, 15,
30, 60 fps, 120 s of frames each:
1. (a) periodic 2 s keyframes with ± 1 frame jitter on each keyframe: no `segment_too_long`, every segment ≤ 4 s.
2. (b) one extra keyframe at every frame position x of a GOP, both encoder behaviours (period kept, GOP restarted): no
   `segment_too_long`.
3. (c) a forward DTS step of 900 ms at every frame position of a GOP, also combined with the (b) worst x: no
   `segment_too_long`.
4. Negative controls with `segmentTargetMs` 2000 and TD 4 (show the tests can fail): case (a) with alternating ± 1 frame
   jitter, and case (b, GOP restarted) with a 900 ms step, each return `segment_too_long`. Case (b) alone cannot fail at 2000:
   no x below 2 s cuts and the restarted GOP ends by 4 s − 1 frame (correction found in T1; pinned by a test).

Pipeline level (the timeline applies `timestampJumpMs`): through the harness of `tests/media_timeline_pipeline.rs`, a
forward RTMP timestamp step of 900 ms stays in the segment and one of 901 ms starts a discontinuity, with no failure.

Added in T5 (review): case (c) also with a 500 ms frame-to-frame step and with +1 frame keyframe jitter, combined with case
(b) at the worst x; negative control with `partTargetMs` 600 and a 600 ms step (fails at 30 and 60 fps; at 10 and 15 fps the
arithmetic stays ≤ 4 s).

Config: the profile keys over `config.example.json` load without problems.

Why each check stays: 1–3 are the R2.3 acceptance cases; 4 proves 1–3 can detect the failure; the pipeline check proves the
timeline keeps a 900 ms step as a gap (the premise of 3); the config check proves the profile can be deployed.

## D3 Operator documentation (R2.1, R2.2, R2.3), `docs/operations.md`

- §6 Limits: memory sizing rule of requirements §2 (HLS per rendition, closed streams within `hls.retentionMs`, recording
  buffer, one FFmpeg per transcoded stream, × 1.2), setting `rtmp.maxStreams` and `rtmp.maxIngestBitrate` from it, the
  measured transcoding example, FFmpeg memory to be measured for the production encoder.
- §7 Ingest timestamps: keyframe interval and segment cut rule, safe interval TD − `segmentTargetMs` / 1000, close reason,
  OBS and PRISM mobile settings; the GOP 2 s profile (D1) with its effects and "restart to apply".
- §8 Alerts: engine RSS against the engine share of the limit; container memory for FFmpeg.

## D4 End-to-end acceptance (main agent)

Release binary with the D1 profile, FFmpeg as the encoder: periodic 2 s GOP (no close, `EXTINF` 2.0); extra keyframes forced
at 0.95 s after each regular keyframe with a GOP restart (no close); 250-frame GOP at 30 fps (closed with `segment_too_long`).
