# HLS retention — Requirements

Status: PENDING (2026-12-10, user): recorded for the next engine requirement; not confirmed, not scheduled. When it is
picked up, the facts of §2 are re-checked against the code of that time, the main agent decides §5 at the review
(user, 2026-12-10), the user confirms, and the design follows.

## 1. Goal

The engine keeps in memory, per rendition, exactly the media its readers need, defined from use instead of from engine
internals. This replaces the current rule (§2 F1). User statement (2026-12-10):

> retention = W (playlist range) + (W + S) (still downloadable after leaving the playlist) + S (segment in progress)
> = 2W + 2S, so that a deployment sets only the window W and the expected GOP.

## 2. Facts (checked 2026-12-10)

| # | Fact | Source |
|---|---|---|
| F1 | Current rule per rendition: the window keeps the newest complete segments covering at least 3 × TD seconds plus `hls.extraWindowSegments` segments, plus the open segment; a segment evicted from the window stays readable (not listed) for 3 × TD, fixed in code. Upper bound: bitrate / 8 × (6 × TD + (3 + `extraWindowSegments`) × S). TD = `hls.maxSegmentDurationSec` | `src/hls/store.rs` (`evict`, `purge_retired`); `docs/operations.md` §6 |
| F2 | S (segment length) is not a setting: a segment ends at the first keyframe at or after `hls.segmentTargetMs` (less half a frame), so S ≈ max(GOP, `segmentTargetMs`) and S ≤ TD. A keyframe interval up to TD − `segmentTargetMs` / 1000 is always safe; above TD the connection is closed (`segment_too_long`) | `src/media/scheduler.rs`; `docs/operations.md` §7 |
| F3 | HLS (RFC 8216 §6.2.2): a live playlist covers at least 3 × TD; a segment removed from a playlist stays available for its own duration plus the duration of the longest playlist that contained it | RFC 8216 |
| F4 | `extraWindowSegments` counts segments, so the seconds it adds change with S; the 3 × TD grace does not depend on the playlist length viewers get | F1 |
| F5 | nex-stream serves viewers its own playlists from the metadata, W = max(`window_secs` 30, 3 × TD), never older than the engine's oldest segment, and sets `extraWindowSegments` 12 with TD 12; a segment leaves the viewer playlist (extra × S − (W − 3 × TD)) seconds before it leaves the engine window. With TD 12 that is 24 s + the 36 s grace = 60 s after removal, against 38 s required by F3 (about 22 s per rendition kept without a reader). Its pending GOP 2 s requirement (TD 4, extra 18, W 30) gives 30 s against 32 s | nex-stream `services/playlist/src/render.rs`, `deploy/base/engine/config.json.tmpl`, `docs/stream-platform_gop2s-profile_requirements.md` |
| F6 | Readers of the engine's segment memory: live viewers (playlist range), viewers holding an older playlist (after removal), LL-HLS viewers (the open segment's parts), metadata snapshots (the window). Not readers: recording uploads (own buffer `recording.maxBufferBytes`), longer DVR (nex-stream S4 serves it from storage), closed connections (kept `hls.retentionMs` as a whole) | `src/recording/`; nex-stream S4 design |
| F7 | `hls.extraWindowSegments` is a documented configuration key (external contract, PC-2) | `docs/operations.md` §6; `config.example.json` |

## 3. Requirements (draft)

- H1 Window by time: the engine lists the newest complete segments covering at least W seconds plus the open segment;
  W is set in seconds and is at least 3 × TD (F3).
- H2 Availability after removal is derived, not set: a segment removed from the window stays readable for its own
  duration plus W (F3). No setting lowers it.
- H3 Resulting retention per rendition at most 2W + 2S seconds of media (S: the longest accepted segment, ≤ TD), plus
  only the bookkeeping slack the design shows to be needed; `docs/operations.md` §6 states the new sizing rule.
- H4 Settings a deployment needs: W, and the keyframe-related settings for the expected GOP (§5 Q1). Nothing else
  changes the retention.
- H5 External contract (PC-2): existing configs keep starting; §5 Q2 decides what `extraWindowSegments` means after
  the change.

## 4. Out of scope

Retention of closed connections (`hls.retentionMs`); recording buffers; nex-stream changes (its `window_secs`, the
pending GOP 2 s requirement) follow in nex-stream once this exists.

## 5. Open questions (decided at the review, after gathering is complete; user, 2026-12-10)

| # | Question | Current recommendation (input to the decision) |
|---|---|---|
| Q1 | Settings shape: (a) W plus the existing TD and `segmentTargetMs`; (b) W plus one "expected maximum GOP" G from which the engine derives `segmentTargetMs` (≤ G, so S ≈ G) and TD (≥ G + `segmentTargetMs` + jitter margin) | (a) for the engine, keeping the GOP 2 s profile as the documented derivation; (b) as a documented table or a deployment-side helper. S cannot be a setting (F2). Also weigh, for either shape: S ≈ max(GOP, `segmentTargetMs`), so a target of 1000 gives 1 s segments to 1 s GOP encoders and doubles the recording PUT requests (nex-stream `docs/stream-platform_gop2s-profile_requirements.md` §7 A3); a target of 2000 needs TD 5 for a 2 s GOP (a keyframe one frame early gives a 4 s segment; worst case about 4.9 s with a 900 ms timestamp step; not covered by `tests/gop2s_profile.rs`) and makes non-LL players start 15 s instead of 12 s behind live |
| Q2 | `extraWindowSegments` after the change: accepted and mapped to W = 3 × TD + extra × `segmentTargetMs`; or accepted and ignored with a warning; or rejected (breaks PC-2) | Mapped, deprecated in the docs |
| Q3 | Default W | 3 × TD, the current default window, so default memory stays about the same |

## 6. Review log

Round 1 (2026-12-10): drafted by the main agent from the user's statement and the analysis of the same day.
Review: none yet; the read-only review runs once requirements gathering is complete (user, 2026-12-10).
Follow-up in nex-stream (pending, starts after an engine release with this requirement): its
`docs/stream-platform_engine-window_requirements.md` sets the window from its viewer playlists (user, 2026-12-10).
Round 2 (2026-12-10): §5 Q1 gets the segment target trade-off (recording PUT cost against TD margin and non-LL
latency) as input to the decision (user).
