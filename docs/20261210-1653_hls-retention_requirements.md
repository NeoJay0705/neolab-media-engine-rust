# HLS retention — Requirements

Status: GATHERING round 3 (2026-12-11, user started it). Facts of §2 re-checked on 2026-12-11; §5b waits for the
user. Then the read-only review runs, the main agent decides §5 at the review (user, 2026-12-10), the user confirms,
and the design follows.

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
| F3 | HLS (RFC 8216 §6.2.2): a live playlist covers at least 3 × TD; a segment removed from a playlist stays available for its own duration plus the duration of the longest playlist that contained it. The duration of a playlist is the sum of its Media Segments (RFC 8216 §3, bis-22 the same), so the open segment's parts do not count | RFC 8216 |
| F12 | HLS 2nd edition (draft-pantos-hls-rfc8216bis-22, the draft that defines LL-HLS, which the engine serves and its code cites): Availability Duration = own duration + longest playlist containing it. For a playlist without ENDLIST the segment must stay downloadable until the time it first appeared in the playlist plus that duration (from removal only with ENDLIST). A segment is listed for about the playlist length, so after removal it needs only about its own duration. Partial Segments: 3 × TD after their EXT-X-PART tag is removed | draft-pantos-hls-rfc8216bis-22 §6.2.2 |
| F4 | `extraWindowSegments` counts segments, so the seconds it adds change with S; the 3 × TD grace does not depend on the playlist length viewers get | F1 |
| F5 | nex-stream serves viewers its own playlists from the metadata, W = max(`window_secs` 30, 3 × TD), never older than the engine's oldest segment, and sets `extraWindowSegments` 12 with TD 12; a segment leaves the viewer playlist (extra × S − (W − 3 × TD)) seconds before it leaves the engine window. With TD 12 that is 24 s + the 36 s grace = 60 s after removal, against 38 s required by F3 (about 22 s per rendition kept without a reader). Its pending GOP 2 s requirement (TD 4, extra 18, W 30) gives 30 s against 32 s | nex-stream `services/playlist/src/render.rs`, `deploy/base/engine/config.json.tmpl`, `docs/stream-platform_gop2s-profile_requirements.md` |
| F6 | Readers of the engine's segment memory: live viewers (playlist range), viewers holding an older playlist (after removal), LL-HLS viewers (the open segment's parts), metadata snapshots (the window). Not readers: recording uploads (own buffer `recording.maxBufferBytes`), longer DVR (nex-stream S4 serves it from storage), closed connections (kept `hls.retentionMs` as a whole) | `src/recording/`; nex-stream S4 design |
| F7 | `hls.extraWindowSegments` is a documented configuration key (external contract, PC-2) | `docs/operations.md` §6; `config.example.json` |
| F8 | The listed range is not exactly W: the engine (and the nex-stream playlist server) adds complete segments from the newest until their sum reaches W, so it lists L complete segments with W ≤ L < W + S, plus the open segment; L = W when W is a multiple of a constant S. The longest playlist that contains a segment is about L (F3 definition) | `src/hls/store.rs` (`evict`); nex-stream `services/playlist/src/render.rs` |
| F9 | The current fixed grace 3 × TD meets F12 (about S needed after removal) but is shorter than F3 (S + L, L ≥ 3 × TD) when the playlist is longer than 3 × TD − S. The code comment cites the bis-22 rule for Partial Segments | `src/hls/store.rs:279-282`, `purge_retired` |
| F10 | The grace is measured on the monotonic wall clock, the window in media seconds. Retired segments are purged only at a segment end or a lookup, so they can stay up to one segment longer than the grace | `src/hls/store.rs` (`evict`, `find`, `purge_retired`) |
| F11 | The nex-stream follow-up and its GOP 2 s addendum exist on nex-stream `origin/main` (`3c09fb4`, `7c139f5`); the local nex-stream checkout is behind it | nex-stream git |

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

## 5b. Gathering round 3: items for the user (2026-12-11)

| # | Item | Recommendation |
|---|---|---|
| P1 | (corrected round 4) Under F3, H2 "own duration plus W" is short by L − W (< S, 0 when W is a multiple of a constant S), because the playlist is L long (F8). Round 3 also counted the open segment, which F3 does not | H2 becomes: own duration plus the longest playlist it was listed in (measured, not set). Cost against 2W + 2S: 0 when W is a multiple of S, else < S |
| P2 | (corrected round 4) H3 "at most 2W + 2S" holds under F3 only when W is a multiple of a constant S and retired segments are purged on time. Otherwise the overshoot (L − W, F8) adds up to S on the window and, with P1, up to S on the grace; varying segment lengths add more. Round 3 also counted the open segment in the playlist and the late purge of F10, which the design can remove | H3 becomes: at most 2L + 2S for a constant S (= 2W + 2S when W is a multiple of S); `docs/operations.md` §6 gives the bound for varying segment lengths from the design |
| P3 | Input to Q2: today extra segments lengthen the window but not the grace; under H2 the grace follows W. Mapping nex-stream's `extraWindowSegments` 12 (TD 12, S 2) gives W 60 and on average about 2W + 1.5S = 123 s of media per rendition (F3) instead of about 97–99 s today, until nex-stream changes its config (its N1). Ignoring it gives W 36 (about 75 s), which is what nex-stream's playlists need today | Decided with Q2 at the review |
| P4 | Input bursts (an encoder sending a backlog faster than real time) make the wall-clock grace (F10) hold more media than the formula; the current rule has the same property | Keep the wall-clock grace (F3 is about time); `docs/operations.md` §6 states the real-time input assumption |
| P5 | A configured W below 3 × TD | A configuration error at start, like the existing `maxSegmentDurationSec` check |
| P6 | Basis of the availability rule: F3 (RFC 8216, from removal; about 2W + 2S, the user's formula) or F12 (bis-22, from first appearance; about W + 2S, max L + 2S + margin). F12 is the rule of the spec whose LL-HLS the engine serves; F3 is the published RFC. Under F12 a client holding a playlist must fetch the oldest segment within about S of its removal; viewers of nex-stream get playlists up to its metadata delay plus the 1 s CDN cache later, which a fixed margin covers | Open for the user (changes the root formula) |

## 6. Review log

Round 1 (2026-12-10): drafted by the main agent from the user's statement and the analysis of the same day.
Review: none yet; the read-only review runs once requirements gathering is complete (user, 2026-12-10).
Follow-up in nex-stream (pending, starts after an engine release with this requirement): its
`docs/stream-platform_engine-window_requirements.md` sets the window from its viewer playlists (user, 2026-12-10).
Round 2 (2026-12-10): §5 Q1 gets the segment target trade-off (recording PUT cost against TD margin and non-LL
latency) as input to the decision (user).
Round 3 (2026-12-11): the user started the requirement. F1–F7 re-checked against `cf91554` (no `src` change since
they were written): they hold. F8–F11 added; §5b lists the corrections found (P1–P5), pending the user.
