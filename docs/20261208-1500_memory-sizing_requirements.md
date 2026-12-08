# memory-sizing (R2) — Requirements

Status: CONFIRMED by the user on 2026-12-08 (round 4, after the requirements review, §5). Round 2 (user, 2026-12-08): encoders are required to send a
2 s keyframe interval; PRISM mobile shows 2 s by default. Round 3: transcoding memory measured (§2).
Source: review `docs/20261207-2237_engine-review_findings.md` D-2 (M-1, M-2, M-3, M-6, I-2, P-1, P-2).
Principles PC-1 / PC-2 of `docs/20261207-2300_reliability-fixes_requirements.md` §1 apply.

## 1. Facts

- F1 HLS memory is per stream rendition, shared by all viewers (`get_segment` returns shared `Bytes`, `src/hls/store.rs:484`).
- F2 TARGETDURATION (TD) is `hls.maxSegmentDurationSec` (`store.rs:327`). The playlist keeps ≥ 3 × TD of complete segments
  and retired segments stay 3 × TD (`store.rs:647,674`); 3 is the HLS rule (RFC 8216), TD is config. `hls.extraWindowSegments`
  adds segments (`store.rs:657`).
- F3 Cut rule (`src/media/scheduler.rs:266-277`): a keyframe ends the segment only when the segment is at least
  `hls.segmentTargetMs` − half a frame long; any frame whose end passes TD closes the connection with `protocol_error` /
  `segment_too_long`. So a segment is shorter than `segmentTargetMs` + the longest GOP, and a keyframe that comes just before
  the target does not cut. A forward timestamp step up to `rtmp.timestampJumpMs` stays inside the segment and lengthens it
  (`src/media/timeline.rs:134-137`); a larger one starts a discontinuity, after which the first keyframe must come within TD
  (`scheduler.rs:307-308`). Transcoded renditions follow the source keyframes (`src/transcode/command.rs:321-324`).
  `docs/operations.md` states none of this.
- F4 OBS with a custom RTMP server applies no service setting; the keyframe interval then is the encoder default, for x264 /
  NVENC / AMD 250 frames = 8.3 s at 30 fps (OBS source, read 2026-12-08). It is set in Settings > Output, Output Mode
  "Advanced", Streaming tab, "Keyframe Interval".
- F5 PRISM Live Studio mobile (closed source): the user reports a default keyframe setting of 2 s (app setting, not measured).
- F6 Release binary, TD 4 (2026-12-08): a 2 s GOP gives `EXTINF:2.00000` segments and a normal close; a 250-frame GOP at
  30 fps is closed with `segment_too_long` (connection duration 3.5 s wall clock; the limit is 4 s of media). TD 4 requires
  `rtmp.timestampJumpMs` < 4000 (`src/config.rs:1068`); omitted it defaults to `min(5000, TD × 500)` = 2000
  (`config.rs:1049-1054`); `config.example.json` sets 5000 explicitly, which fails the check.
- F7 `hls.*` and `rtmp.timestampJumpMs` are not reloadable (`src/reload/mod.rs:67-76`): a profile change needs a restart.
- F8 `engine_memory_bytes{type="rss"}` is the engine process only (`src/metrics/engine.rs:320`); FFmpeg children are not in it.

## 2. Memory

Rule (HLS data per rendition, upper bound): bitrate / 8 × (6 × TD + (3 + `extraWindowSegments`) × S), S = segment length
(about the GOP, at least `segmentTargetMs`); the 3 × S covers the open segment and the overshoot of window and grace.
Process limit ≥ base + Σ over admitted streams of their renditions + closed streams within `hls.retentionMs` (not counted by
`rtmp.maxStreams`) + `recording.maxBufferBytes` when recording is on + one FFmpeg process per transcoded stream; × 1.2 margin.
The bitrate is the one the deployment sizes for; `rtmp.maxIngestBitrate` (default 20 Mbit/s) must be set to it, or the bound
does not hold.

One 6.17 Mbit/s rendition (the M1 load sample, 1080p60; memory follows the bitrate, not resolution or frame rate), S = 2 s:

| Profile | Media kept (bound) | HLS RAM | × 1.2 |
|---|---|---|---|
| TD 12 (default) | 78 s | about 60 MB | about 72 MB |
| TD 4 | 30 s | about 23 MB | about 28 MB |

Measured (release binary, TD 4, `transcode.encoder` `cpu` = libx264, synthetic 1080p60 H.264 source at 6 Mbit/s, ladder
1080/720/480/360/160 at 6/2.5/1.2/0.7/0.3 Mbit/s, 30 fps): the 1080 entry is skipped (`src/transcode/plan.rs:129`); 5
variants, audio muxed in each, `BANDWIDTH` sum 11.8 Mbit/s; engine RSS 46 MB, one FFmpeg process 161 MB; about 0.2 GB per
transcoded stream. The FFmpeg figure holds for this encoder and ladder only; the encoder used in production must be measured
on the target host.

## 3. Requirements

| # | Requirement | State |
|---|---|---|
| R2.1 | `docs/operations.md` gives the §2 sizing rule, how to set `rtmp.maxStreams` and `rtmp.maxIngestBitrate` from it, an alert on `engine_memory_bytes{type="rss"}` relative to the engine's share of the limit, and that FFmpeg memory needs a container (cgroup) alert | CONFIRMED |
| R2.2 | `docs/operations.md` states the cut rule of F3 in operator terms: a keyframe interval up to TD − `segmentTargetMs` / 1000 is always safe, up to TD only when strictly periodic; the close reason otherwise; encoder settings for OBS (Advanced mode, keyframe interval 2 s; the custom-server default is 8.3 s at 30 fps) and PRISM mobile (default 2 s) | CONFIRMED |
| R2.3 | The deployment requires a 2 s keyframe interval. A documented "GOP 2 s" profile sets `hls.maxSegmentDurationSec`, `hls.segmentTargetMs` and `rtmp.timestampJumpMs` so that an encoder at 2 s is never closed in the acceptance cases: (a) periodic 2 s keyframes with timestamp jitter of ± 1 frame, (b) an extra keyframe at any point of a GOP (scene switch), (c) a forward timestamp step up to the profile's `timestampJumpMs`. Target TD 4 (about 23 MB per 6.17 Mbit/s rendition); a larger TD only if the cases cannot be met, with its memory. The profile lists its effects: non-LL start position and hold timeout (3 × TD), steps above `timestampJumpMs` start a discontinuity, first keyframe after a discontinuity within TD, a multitrack track is dropped after TD of held frames (`src/media/pipeline.rs:379`), applied by restart (F7) | CONFIRMED (values: design) |
| R2.4 | No engine code change. Engine defaults and `config.example.json` stay (the example is pinned to the defaults by `tests/config.rs:556`); the profile goes into the deployment config. Tests for R2.3 are allowed | CONFIRMED |
| R2.5 | Disk offload (review M-6) is recorded as not adopted: about 770 MB/s and 66 TB per day of writes at 1000 pass-through streams of 6.17 Mbit/s, beyond cloud disk throughput and SSD endurance; transcoding hosts are CPU- or encoder-bound (M3 report: 8 streams on CPU at 1080p30 with 3 encoders, §3; 2 streams on the GeForce NVENC limit, §4), not memory-bound | CONFIRMED |
| R2.6 | Out of scope: different keyframe intervals per ingest URL (TD is one value per process; needs separate instances or code) | DEFERRED (user) |

## 4. Notes for the design

- N1 Candidate profile: TD 4, `segmentTargetMs` 1000, `timestampJumpMs` ≤ 1000. With `segmentTargetMs` 1000 a 2 s GOP still
  gives 2 s segments and the same memory, and a keyframe interval up to about 3 s is safe; the jump value bounds case (c).
  The design must check the cases of R2.3 against F3 and test them.

## 5. Requirements review (review-agent-fable, 2026-12-08) and disposition

| # | Finding | Disposition |
|---|---|---|
| 1 | TD 4 tolerates a 4 s GOP only if strictly periodic; N1 is a real risk | Accepted: F3, R2.2, R2.3 acceptance cases, N1 |
| 2 | `timestampJumpMs` < 4000 is only the validity check; default 2000 when omitted | Accepted: F6, R2.3 case (c), N1 |
| 3 | Sizing not an upper bound (ingest cap, 3 × S, extra window, recording buffer) | Accepted: §2 rule, R2.1 |
| 4 | Budget formula not written once | Accepted: §2 |
| 5 | RSS alert misses FFmpeg | Accepted: F8, R2.1 |
| 6 | FFmpeg figure is CPU encoder only | Accepted: §2 |
| 7 | Missing ingest effects of TD 4 | Accepted: R2.3 effects |
| 8 | Profile needs a restart | Accepted: F7, R2.3 |
| 9 | "Closed after 3.5 s" | Accepted: F6 states wall clock vs media time |
| 10 | "About 8 streams per host" unsourced | Partly rejected: M3 §3 shows 8 CPU streams at 1080p30; the GPU figure (2) added with its source |
| 11 | Unnecessary detail (F4 list, parity reason, F7 length) | Accepted |
