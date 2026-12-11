# HLS retention — Design

Status: IMPLEMENTED (2026-12-12, tasks T0–T7 done). CONFIRMED by the user on 2026-12-11 (round 2, A1, A2, A3 and U1 as recommended; the read-only review by
review-agent-fable is applied, §6). Requirements: `docs/20261210-1653_hls-retention_requirements.md` (CONFIRMED, round 8). Tasks:
`docs/20261211-2330_hls-retention_tasks.md`.

## 1. Facts used by the design (checked 2026-12-11)

| # | Fact | Source |
|---|---|---|
| E1 | `RenditionState` keeps `window: Vec<SegmentRec>` (rendered as the playlist through `PlaylistView`, which borrows the slice) and `retired: Vec<Retired { seg, at }>`; `evict` runs at every segment end, `purge_retired` at evict and at a lookup that misses the window, so an expired retired segment is never served. `end()` and rendition removal evict nothing. Snapshots read only the window | `src/hls/store.rs` (`find`, `snapshot`, `segment_end`, `end`, `evict`, `purge_retired`) |
| E2 | The playlist lists a segment's parts while the playlist after it (`segment_duration`: complete duration, or the sum of the open segment's parts) is at most 3 × TD | `src/hls/playlist.rs:31-38,55-62` |
| E3 | The store reads time through an injected monotonic clock (`StoreOptions.mono`); Node-parity tests drive it with a fake clock | `src/hls/store.rs:830`; `tests/hls_node.rs` header |
| E4 | `HlsConfig.extra_window_segments` is read in `evict` only; `Config::to_node_json` lists the resolved keys and drives the reload `ignored` field, compared with Node's `parseConfig` by `tests/reload_node.rs`; `tests/main_start.rs` gives `config.example.json` to Node too | `src/config.rs:125,398-470,1003-1047`; `src/reload/mod.rs`; `tests/reload_node.rs:1-9` |
| E5 | Node's store computes `keepMin + extraWindowSegments`; without the key it never evicts (NaN), so Node-side configs of parity tests must keep `"extraWindowSegments": 0` | `node:src/hls/store.ts:389`; `tests/{hls,pipeline,pipeline_m3,metadata}_node.rs` |
| E6 | Rust tests setting the key: `config`, `gop2s_profile`, `hls_http`, `hls_node`, `http_client_gone`, `http_node`, `media_timeline_pipeline`, `metadata_node`, `multitrack`, `pipeline_m3_node`, `pipeline_node`, `reload_node`, helpers `hls`, `media`, `transcoded_audio_rig`. `hls_http.rs` has the ported test of the old 3 × TD grace (`evicted_media_stays_downloadable_for_3_x_targetduration…`) | `grep` of `tests/`; `tests/hls_http.rs:1025` |
| E7 | Node repository files that pass the key to this engine's binary: `test/e2e/ertmp-e2e.test.ts` (10), `test/e2e/ingest-compat.test.ts` (40), `test/helpers/transcode-e2e.ts` (30, used by `container`, `metadata-builder`, `transcode-e2e`, `recording-vod`); they run only in `e2e.yml`; `ci.yml` does not set the key. `diff.suite.ts` is in no workflow. `test/helpers/engine-cmd.ts` has `usingEngineBin()` | Node repository at the pin `79cc9a9`; `.github/workflows/{ci,e2e}.yml`, `.github/actions/setup/action.yml` |

## 2. Decisions

| ID | Req | Decision | Reason |
|---|---|---|---|
| DD1 | H1, H4 | New key `hls.windowSec`, integer seconds, default 3 × `maxSegmentDurationSec` (resolved at parse, listed by `to_node_json`). Errors: `hls.windowSec: must be >= 3 * hls.maxSegmentDurationSec`; above 2147483 the existing range error. Not reloadable: a change shows in the reload `ignored` field as for the other `hls.*` keys. `config.example.json` does not list it (the default applies) | Seconds like `maxSegmentDurationSec`; deadlines are compared on the clock and never set as timers (A2); the example file is also read by Node (E4) |
| DD2 | H1, H5 | `evict` keeps the newest complete segments whose sum reaches W (`need = W`, no extra count). `extra_window_segments` is deleted from `HlsConfig`, the parser key list, `to_node_json`, `config.example.json` and the Rust-side test configs; the key then fails as `hls.extraWindowSegments: unknown key`. The doc comment of `RenditionState` states the new rule | Default W = 3 × TD gives today's default window, so default playlists do not change |
| DD3 | H2 (A3) | Per listed segment, next to the window (not in `SegmentRec` output, snapshots or playlists): `listed_at` (clock at its segment end); `longest` (largest sum of complete segments of the window while listed, updated after each evict); `parts_unlisted_at` (clock of the first part or segment-end event where the playlist after it, by `segment_duration`, exceeds 3 × TD, cleared if a later event lists its parts again; set at eviction if still empty). At eviction: `deadline = ceil(max(listed_at + (duration + longest) × 1000, parts_unlisted_at + 3 × TD × 1000, evicted_at)) + 5000` ms; readable while clock ≤ deadline | Same measures as the renderer (E2) and nex-stream (F4, F5); ceil so a deadline is never early; `evicted_at` gives every segment at least M after it leaves the playlist (A3) |
| DD4 | H3 (A1) | Expired retired segments are purged at every part event, every segment end and every lookup miss (as today), inside the event that adds media. No timer | Media is added only by events, so the peak is measured right after a purge: the H3 bound holds without extra (§3). No timer lifecycle at close and shutdown. A rendition without media keeps its expired retired segments until its next event or its connection's removal (A1) |
| DD5 | H2 | Inits: `collect_inits` unchanged; an init stays while a window or retired segment refers to it | It follows the segments' availability |
| DD6 | H5 | Node repository: in the three E7 files, `usingEngineBin()` selects `windowSec: 3 × TD + n × TD` instead of `extraWindowSegments: n` (TD = the test's `maxSegmentDurationSec`, default 12); local commit, pushed only with the user's approval (U1), then pinned in `.github/actions/setup/action.yml`. The Node engine and `diff.suite.ts` unchanged | Each segment is at most TD, so the window is at least the Node window those tests rely on |
| DD7 | H2, H5 | Node-parity tests keep comparing playlists, master playlists, window segments and metadata with Node at W = 3 × TD; Node-side configs keep `"extraWindowSegments": 0` (E5). Named exceptions: (1) lookups of segments and parts outside the Rust window, and of init versions not referenced by the Rust window, leave the Node comparison (DD3 / V2 cover them); (2) `reload_node.rs` maps `hls.windowSec` (Rust) and `hls.extraWindowSegments` (Node) out of the compared leaf maps, parse results and `ignored` lists; (3) the second `hls` set of `hls_node.rs` drops `extraWindowSegments` 2 and keeps `partTargetMs` 1000; (4) `hls_http.rs`'s 3 × TD grace test is rewritten into V2 | Availability after removal and the config key set are the approved differences (H2, H5); every other comparison stays |

## 3. Bound (H3)

Real-time input. Segment x starts at b, is listed at a = b + d (d ≤ S_max) and is evicted when the newer complete
segments reach W, at e < a + W + S_max; the longest playlist containing it is < W + S_max. Then: media deadline − a <
d + W + S_max ≤ W + 2 × S_max; the playlist after x exceeds 3 × TD at the first part event after a + 3 × TD, so
parts_unlisted_at ≤ a + 3 × TD + P and part deadline − a ≤ 6 × TD + P; floor e − a < W + S_max. Each plus M. Media is
added only by events and each event first purges every deadline already passed, so right after any event the oldest
kept media started less than max(W + 3 × S_max, 6 × TD + S_max + P) + M ago: the H3 bound. Exact peaks with S 2, P 0.5:
TD 4 / W 30 → 39.0 s (media deadline), TD 12 / W 60 → 79.5 s (part deadline, parts unlisted at a part event).

## 4. Verification (each kept because a requirement needs it)

| # | Check | Req | Why it cannot be dropped |
|---|---|---|---|
| V1 | Config: absent W → 3 × TD; W = 3 × TD − 1 rejected with the DD1 text; W 2147484 rejected; `extraWindowSegments` rejected as unknown key; a reload changing `windowSec` lists `hls.windowSec` as ignored | H1, H5 | Each is a stated rule of H1 / H5 |
| V2 | Availability, fake clock, deadlines computed by hand in the test comments from DD3: (a) TD 4, W 12, S 2 (part deadline); (b) TD 3, W 31, S 3 (media deadline with longest 33 ≠ W); (c) TD 12, W 120, 2 s segments then one 10 s segment (floor: evicted_at + M); (d) a codec change: the old init is served while its last retired segment is, then dropped at the next eviction. For (a)–(c): the segment and one of its parts served at the deadline, 404 at deadline + 1 ms. Also the W above 3 × TD window (port of `extra_window_segments_keeps_more_segments` to `windowSec`) | H1, H2 | The only proof of the window by time, both deadlines, the measured longest playlist, the floor and the inits |
| V3 | Peak: unit test inside `store.rs` (no lookups, which would purge), real-time feed with fake clock, constant S 2, parts of 0.5 s, at least 10 × W; held media (window + open + retired) after every event; peak == 39.0 s for TD 4 / W 30 and == 79.5 s for TD 12 / W 60 | H3 | Exact peaks fail if removal waits for segment ends or if parts are unlisted only at eviction |
| V4 | Regression: `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`, the `ci.yml` black-box list, the `e2e.yml` list with the DD6 Node commit | all | The change touches the store every output path uses |
| V5 | `docs/operations.md` §6 replaces the old formula (line 74) by the H3 rule, with DD4's behaviour without media and the real-time input assumption; §7 profile memory figures updated; `CHANGELOG.md` unreleased entry: `hls.windowSec` added, `hls.extraWindowSegments` removed (start fails), availability after removal changed | H3, H5 | Operators size memory and migrate configs from these |

## 5. For the user

| # | Item | Recommendation |
|---|---|---|
| A1 | H3 says a segment is removed once both deadlines have passed. DD4 removes it at the first part, segment end or lookup after that; a rendition that receives no media adds nothing, so the bound holds. (Round 1 proposed "+ P" to the bound; the review showed the bound holds without it) | H3 first sentence: "removed at the first part, segment end or lookup after both H2 deadlines; a rendition that receives no media adds no media" |
| A2 | H1 limits W so that a derived deadline in ms stays within the timer limit; no deadline is a timer, and the literal rule would reject the default W at the largest TD accepted today | H1: W ≤ 2147483 |
| A3 | The playlist duration excludes the open segment, so a segment can stay listed longer than its media deadline (e.g. TD 12, W 120, 2 s segments then one 10 s segment: removed from the playlist and 404 at once); the margin M of D1 then covers nothing | H2 gains a floor: readable at least M after it leaves the playlist (DD3 `evicted_at`); the H3 bound does not change |
| U1 | DD6 needs a commit in the Node repository and, for `e2e.yml` on GitHub, its push and a new pin here. Until then `e2e.yml` on GitHub fails at engine start; `ci.yml` is not affected | Commit locally in T4; push and pin after your approval (T7) |

## 6. Review log

Round 1 (2026-12-11): drafted by the main agent from the confirmed requirements.
Round 2 (2026-12-11): read-only review by review-agent-fable of design and tasks (no file changed; checked by the main
agent against the cited code: `node:src/hls/store.ts:389`, `tests/reload_node.rs:1-9`, `tests/hls_http.rs:1025`,
`tests/config_timer_bounds.rs:26`, `tests/recording_s3.rs:1-3`). All findings accepted: B1 High, peaks are measured
right after the purging event, so "+ P" was wrong and the round 1 limits did not detect late removal (§3, V3, A1);
B2 High, Node needs `extraWindowSegments` and `reload_node.rs` compares key sets (E5, DD7, DD1); B3 inits kept longer
and the old grace test (DD5, DD7, V2 d); B4 a listed segment can outlive its media deadline (A3, DD3); B5 a config
whose parts are unlisted before eviction (V3 TD 12 / W 60); B6 peak observed inside `store.rs` (V3); B7 behaviour
without media (A1); B8 ceil and re-listed parts (DD3); B9 names and texts (`to_node_json`, ASCII error text, F10 of
the requirements); B10 `recording_s3` not needed, T5 does not need T3, T7 evidence (V4, tasks). Verification merged:
the round 1 V2 (window) joins V2 (availability); the round 1 statement "default playlists unchanged" is covered by the
unchanged Node-parity comparisons in V4.
Round 2 confirmed by the user (2026-12-11); requirements H1, H2, H3 updated (T0).
