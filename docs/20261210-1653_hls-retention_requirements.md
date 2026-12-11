# HLS retention — Requirements

Status: IMPLEMENTED 2026-12-12 (design and tasks `docs/20261211-2330_hls-retention_*.md`). CONFIRMED by the user on 2026-12-11 (round 6), after the read-only review (review-agent-neon), which decided
every open item at the user's request; the main agent checked and accepted the findings and decisions (§6). Round 7
(user): `hls.extraWindowSegments` is removed (H5, D4); O1 accepted (H3 in W only). Round 10 (user): A1, A2, A3 of the
design review accepted (H1, H2, H3). Design: `docs/20261211-2330_hls-retention_design.md`.

## 1. Goal

The engine keeps in memory, per rendition, exactly the media its readers need, defined from use instead of from engine
internals, and a deployment sets only the window W in seconds next to the existing keyframe-related settings.
The user's first formula (2026-12-10), W + (W + S) + S = 2W + 2S, came from RFC 8216; §5 D1 replaces it by the
rules of the HLS 2nd edition, which also covers the Partial Segments that formula left out.

## 2. Facts (checked 2026-12-11)

| # | Fact | Source |
|---|---|---|
| F1 | Current rule per rendition: the window keeps the newest complete segments covering at least 3 × TD seconds plus `hls.extraWindowSegments` segments, plus the open segment; a segment evicted from the window stays readable (not listed) for 3 × TD, fixed in code. Upper bound: bitrate / 8 × (6 × TD + (3 + `extraWindowSegments`) × S). TD = `hls.maxSegmentDurationSec` | `src/hls/store.rs` (`evict`, `purge_retired`); `docs/operations.md` §6 |
| F2 | S (segment length) is not a setting: a segment ends at the first keyframe at or after `hls.segmentTargetMs` (less half a frame), so S ≈ max(GOP, `segmentTargetMs`) when the GOP is at least the target, and S ≤ TD; above TD the connection is closed (`segment_too_long`) | `src/media/scheduler.rs`; `docs/operations.md` §7 |
| F3 | HLS 2nd edition (draft-pantos-hls-rfc8216bis-22 §6.2.2; it defines the LL-HLS the engine serves and its code cites): a live playlist covers at least 3 × TD. Availability Duration of a Media Segment = its duration + the duration of the longest playlist that contained it; in a playlist without ENDLIST the segment stays downloadable until the time it first appeared plus that duration. A Partial Segment stays downloadable for 3 × TD after its EXT-X-PART tag is removed. The duration of a playlist is the sum of its Media Segments (§4.1, the same in RFC 8216) | bis-22 §4.1, §6.2.2 |
| F4 | The engine and the nex-stream playlist server list a segment's EXT-X-PART tags while the playlist after it is at most 3 × TD long. A segment's bytes are its parts (shared, not copied), so keeping the parts readable keeps the segment's media | `src/hls/playlist.rs:55-62`, `src/hls/store.rs` (`get_part`, `get_segment`); nex-stream `services/playlist/src/render.rs:139-145` |
| F5 | Both list complete segments from the newest until their sum reaches W, so a playlist holds L seconds of complete segments with W ≤ L < W + S (L = W when W is a multiple of a constant S), plus the open segment | `src/hls/store.rs` (`evict`); nex-stream `services/playlist/src/render.rs:124-137` |
| F6 | Readers of the engine's segment memory: live viewers (playlist range), viewers holding an older playlist, LL-HLS viewers (parts of the open segment and of recent complete segments, F4), metadata snapshots (the window). Not readers: recording uploads (own buffer `recording.maxBufferBytes`), longer DVR (nex-stream S4, from storage), closed connections (kept `hls.retentionMs` as a whole) | `src/recording/`; `src/hls/store.rs`; nex-stream S4 design |
| F7 | nex-stream viewers get its playlists, not the engine's: W = max(`window_secs` 30, 3 × TD), never older than the engine's oldest segment; its engine config sets TD 12 and `extraWindowSegments` 12. Non-blocking media playlists are `no-cache`, blocking ones `max-age=1` at the CDN | nex-stream `services/playlist/src/render.rs`, `services/playlist/src/http.rs:215,294`, `deploy/base/engine/config.json.tmpl` |
| F8 | `hls.extraWindowSegments` is a documented configuration key (external contract, PC-2); an unknown key in a config section is a configuration error (`<section>.<key>: unknown key`); `hls.*` keys are not applied by a `SIGHUP` reload | `docs/operations.md` §2, §6; `config.example.json`; `src/config.rs` (`sub`) |
| F10 | Configs that set `hls.extraWindowSegments` today: nex-stream (template and its copies, value 12), Rust tests and `config.example.json` of this repository, and Node black-box suite files run against this engine (`node:test/e2e/ertmp-e2e.test.ts`, `node:test/e2e/ingest-compat.test.ts`, `node:test/helpers/transcode-e2e.ts`; `node:test/diff/diff.suite.ts` is in no workflow) | grep of the three repositories |
| F9 | The current grace runs on the monotonic clock; retired segments are purged only at a segment end or a lookup miss, so they can stay up to one segment longer than the grace | `src/hls/store.rs` (`evict`, `find`, `purge_retired`) |

## 3. Requirements

- H1 Window by time: each rendition's playlist lists the newest complete segments whose sum reaches at least W
  seconds, plus the open segment. W is set in seconds, defaults to 3 × TD, and is not reloadable (like the other
  `hls.*` keys). W below 3 × TD or above 2147483 (W in ms within the timer limit 2147483647, R1.10) is a
  configuration error at start.
- H2 Availability is derived, not set: on the monotonic clock, a complete segment (its parts and the whole segment)
  stays readable until both deadlines of F3 have passed, each plus a fixed margin M = 5 s:
  (1) Media Segment: the time it first appeared in the playlist + its duration + the duration of the longest playlist
  that contained it (sum of complete segments); (2) Partial Segments: the time its EXT-X-PART tags left the playlist
  + 3 × TD. In any case it stays readable at least M after it leaves the playlist. No setting lowers a deadline.
- H3 Retention and sizing: a segment is removed at the first part, segment end or lookup after its H2 deadlines,
  without waiting for the next segment end; a rendition that receives no media adds no media. Under real-time input, media kept per rendition is at most max(W + 3 × S_max, 6 × TD + S_max + P) + M,
  where S_max is the longest segment expected (≤ TD) and P = `hls.partTargetMs` / 1000. `docs/operations.md` §6 states
  this rule and its real-time input assumption.
- H4 Settings: W plus the existing `hls.maxSegmentDurationSec`, `hls.segmentTargetMs` and `rtmp.timestampJumpMs`;
  profiles stay in `docs/operations.md` §7. Nothing else changes live retention.
- H5 External contract change (PC-2, approved by the user 2026-12-11): `hls.extraWindowSegments` is removed with
  everything that serves only it (config field, window rule, documentation, tests). A config that still sets it fails
  at start with the existing unknown-key error (F8). Every config of F10 is updated before it runs against this
  release: nex-stream in the same upgrade (its engine-window requirement N1), the Node black-box runs by the
  regression method the design chooses.

Examples at 6.17 Mbit/s per rendition (0.77 MB per second of media), S_max 2, P 0.5:

| Config | Today (F1 bound) | H3 bound | Dominant rule |
|---|---|---|---|
| TD 12, W 36 (engine default) | 78 s | 79.5 s (61 MB) | Partial Segments (6 × TD) |
| TD 12, `extraWindowSegments` 12 (nex-stream today; after the change it sets W 60 to keep its playlist) | 102 s | 79.5 s (61 MB) | Partial Segments |
| TD 4, W 30 (nex-stream GOP 2 s profile; today `extraWindowSegments` 18) | 66 s | 41 s (32 MB) | Media Segments (W + 3 × S_max) |

S is the real segment length, not a setting (F2). Under the GOP 2 s profile (`segmentTargetMs` 1000) a strict 2 s
keyframe interval gives S = 2 (exact peak 39 s, since L = W); frame jitter, an extra keyframe (scene switch) or a 1 s encoder make it vary between
about 1 and 3 s, and S_max ≤ TD = 4 bounds it: at most max(30 + 3 × 4, 6 × 4 + 4 + 0.5) + 5 = 47 s (36 MB).

## 4. Out of scope

Retention of closed connections (`hls.retentionMs`); recording buffers; the EXT-X-PART listing length (F4; shortening
it needs the engine and nex-stream together); nex-stream changes (its engine window and the GOP 2 s profile follow in
nex-stream once this exists).

## 5. Decisions (review-agent-neon at the user's request, accepted by the main agent, 2026-12-11)

| # | Item | Decision | Reason |
|---|---|---|---|
| D1 | Basis of availability (was P6) | HLS 2nd edition (F3), both the Media Segment and the Partial Segment rule, margin M = 5 s | The spec the engine serves; it keeps only what readers need. M covers the nex-stream metadata delay, the 1 s CDN cache of blocking playlists (F7) and client fetch time. A player paused for longer than about S + M without reloading its playlist gets 404 for the oldest segment and must reload |
| D2 | Longest playlist (was P1) | Measured per segment, not taken as W | L can exceed W by up to S (F5) |
| D3 | Bound (was P2, O1) | H3 in W only, with on-time removal | 2W + 2S holds only for W a multiple of a constant S and leaves out the Partial Segments |
| D4 | `extraWindowSegments` (was Q2, P3) | Removed (H5; user, round 7, replaces the review's deprecation) | W covers its use; compatibility is not needed (user). Fail fast at start instead of ignoring it, so a forgotten config does not silently shorten a playlist |
| D5 | Input bursts (was P4) | Keep the monotonic clock; document the real-time input assumption | Availability is about elapsed time; the current rule behaves the same |
| D6 | W limits (was P5) | H1 | Same style as the existing `hls` checks; the upper limit keeps timer arithmetic valid |
| D7 | Settings shape (was Q1) | W plus the existing keys | S cannot be a setting (F2); no single GOP value fixes `segmentTargetMs` (recording PUT cost) and TD (margin, latency) together |
| D8 | Default W (was Q3) | 3 × TD | The HLS minimum and today's default window |

## 5b. Open (round 7)

| # | Item | Recommendation |
|---|---|---|
| O1 | L appears only in the H3 bound and in F5. The setting stays W (L follows from W and the real segments and cannot be set). H3 can use one bound in W for every case, since L < W + S: max(W + 3 × S_max, 6 × TD + S_max + P) + M, S_max = the longest segment expected (≤ TD). Cost: the stated bound is up to one S higher than the exact one when W is a multiple of a constant S (GOP 2 s profile with S 2: 41 s instead of 39 s, about 1.5 MB per 6.17 Mbit/s rendition) | Accepted by the user (round 8): H3 uses this bound; L stays only as the measured "longest playlist" (H2) |

## 6. Review log

Round 1 (2026-12-10): drafted by the main agent from the user's statement and the analysis of the same day.
Follow-up in nex-stream (pending, starts after an engine release with this requirement): its
`docs/stream-platform_engine-window_requirements.md` sets the window from its viewer playlists (user, 2026-12-10).
Round 2 (2026-12-10): Q1 got the segment target trade-off (recording PUT cost against TD margin and non-LL latency).
Round 3 (2026-12-11): the user started the requirement; facts re-checked against `cf91554`; corrections P1–P5 listed.
Round 4 (2026-12-11): P1 and P2 corrected against the RFC 8216 and bis-22 texts (round 3 had counted the open segment
in the playlist duration and the late purge); the bis-22 availability rule added as P6.
Round 5 (2026-12-11): read-only review by review-agent-neon; the user asked it to decide the open items. Findings
accepted after checking: R-1 High (bis-22 also requires Partial Segments 3 × TD after their EXT-X-PART tag leaves,
and both playlist servers list parts for 3 × TD, so parts dominate at TD 12 and the round 4 "halves the memory" held
only for W above 3 × TD); R-2 unit error in the `extraWindowSegments` mapping; R-3 W together with
`extraWindowSegments`; R-4 upper limit and reload of W; R-5 the 2W + 2S formula and P3 figures superseded; R-6 fact
citations (§4.1, F5 wording, LL-HLS readers); R-7 CDN cache source line; R-8 precision of P1, P2 and old facts; R-9
facts and text not needed (old F4, F11, nex-stream arithmetic, RFC 8216 basis) removed. Decisions in §5.
Round 6 (2026-12-11): the user agreed and asked what 39 s is in memory (about 30 MB per 6.17 Mbit/s rendition, media
bytes, H3 bound) and what L, S and P are and S under the GOP 2 s profile; the varying-S bound of that profile added.
Round 7 (2026-12-11): the user asked whether W is still needed now that L exists (W stays the setting; O1 proposes
dropping L from the stated bound) and removed `hls.extraWindowSegments` without compatibility (H5, D4, F8, F10).
Round 8 (2026-12-11): the user accepted O1; H3 states the bound in W only (GOP 2 s profile 41 s, exact peak 39 s).
Round 9 (2026-12-11): F10 corrected by the design review (`transcode-e2e.ts` added). The design review proposes A1
(H3 wording), A2 (H1 limit) and A3 (H2 floor), waiting for the user (design §5).
Round 10 (2026-12-11): the user accepted A1 (H3 wording), A2 (H1 limit W ≤ 2147483) and A3 (H2 floor: at least M after
leaving the playlist).
