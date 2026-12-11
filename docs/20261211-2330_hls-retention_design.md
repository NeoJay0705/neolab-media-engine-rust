# HLS retention — Design

Status: DRAFT round 1 (2026-12-11), waiting for the user's review. Requirements:
`docs/20261210-1653_hls-retention_requirements.md` (CONFIRMED, round 8). Tasks: `docs/20261211-2330_hls-retention_tasks.md`.

## 1. Facts used by the design (checked 2026-12-11)

| # | Fact | Source |
|---|---|---|
| E1 | `RenditionState` keeps `window: Vec<SegmentRec>` (rendered as the playlist through `PlaylistView`, which borrows the slice) and `retired: Vec<Retired { seg, at }>`; `evict` runs at every segment end, `purge_retired` at evict and at a lookup that misses the window. A lookup never serves an expired retired segment (it purges first) | `src/hls/store.rs` (`find`, `segment_end`, `evict`, `purge_retired`) |
| E2 | The playlist lists a segment's parts while the playlist after it (`segment_duration`: complete duration, or the sum of the open segment's parts) is at most 3 × TD | `src/hls/playlist.rs:31-38,55-62` |
| E3 | The store reads time through an injected monotonic clock (`StoreOptions.mono`); Node-parity tests drive it with a fake clock | `src/hls/store.rs:830`; `tests/hls_node.rs` header |
| E4 | `HlsConfig.extra_window_segments` is read in `evict` only; the config JSON (`Config::to_json`) lists the resolved keys and drives the `ignored` field of a reload | `src/config.rs:125,398-470,1003-1047` |
| E5 | Rust tests setting the key: `config`, `gop2s_profile`, `hls_http`, `hls_node`, `http_client_gone`, `http_node`, `media_timeline_pipeline`, `metadata_node`, `multitrack`, `pipeline_m3_node`, `pipeline_node`, `reload_node`, helpers `hls`, `media`, `transcoded_audio_rig` | `grep` of `tests/` |
| E6 | Node repository files that pass the key to this engine's binary: `test/e2e/ertmp-e2e.test.ts` (10), `test/e2e/ingest-compat.test.ts` (40), `test/helpers/transcode-e2e.ts` (30, used by `container`, `metadata-builder`, `transcode-e2e`, `recording-vod`); all run only in `e2e.yml`. The `ci.yml` black-box list does not set it. `test/diff/diff.suite.ts` (the port-era differential suite) is in no workflow. `test/helpers/engine-cmd.ts` has `usingEngineBin()` | Node repository at the pin `79cc9a9`; `.github/workflows/{ci,e2e}.yml`, `.github/actions/setup/action.yml` |

## 2. Decisions

| ID | Req | Decision | Reason |
|---|---|---|---|
| DD1 | H1, H4 | New key `hls.windowSec`, integer seconds, default 3 × `maxSegmentDurationSec` (resolved at parse, shown by `to_json`). Errors: `hls.windowSec: must be >= 3 × hls.maxSegmentDurationSec`; above 2147483 the existing range error (W in ms fits the timer limit). Not reloadable: a change shows in the reload `ignored` field as for the other `hls.*` keys | Seconds like `maxSegmentDurationSec`; the deadlines of DD3 are compared on the clock and never set as timers, so no other limit is needed (see A2) |
| DD2 | H1, H5 | `evict` keeps the newest complete segments whose sum reaches W (`need = W`, no extra count). `extra_window_segments` is deleted from `HlsConfig`, the parser key list, `to_json`, `config.example.json` and the tests; the key then fails as `hls.extraWindowSegments: unknown key` | Default W = 3 × TD gives today's default window, so default playlists do not change |
| DD3 | H2 | Per listed segment the store keeps three values next to the window (not in `SegmentRec` output, snapshots or playlists): `listed_at` (clock at its segment end), `longest` (largest sum of complete segments of the window while it is listed, updated after each evict), `parts_unlisted_at` (clock at the first part or segment-end event where the playlist after it, by `segment_duration`, exceeds 3 × TD; at the latest its eviction). At eviction `Retired` gets `deadline = max(listed_at + (duration + longest) × 1000, parts_unlisted_at + 3 × TD × 1000) + 5000` ms; it is readable while clock ≤ deadline | Same measures as the playlist renderer (E2), so the engine's own playlist and nex-stream's (same rules, F4, F5) are covered; M = 5 s fixed in code |
| DD4 | H3 | Expired retired segments are purged at every part event, at every segment end and at a lookup miss (as today). No timer | A part arrives every P of media while the stream runs; with no media, nothing is added, so the peak is not raised. Avoids a timer per rendition and its lifecycle at close and shutdown. Cost: removal up to one part late, see A1 |
| DD5 | H3 | Inits: unchanged (`collect_inits` keeps the inits of window and retired segments) | Not part of the bound; follows the segments |
| DD6 | H5 | Node repository: in the three files of E6, `usingEngineBin()` selects `windowSec: 3 × TD + n × TD` instead of `extraWindowSegments: n` (TD = the test's `maxSegmentDurationSec`, default 12); a local commit, pushed only with the user's approval (U1); then `.github/actions/setup/action.yml` pins it. The Node engine itself and `diff.suite.ts` are not changed | Each segment is at most TD, so the window is at least as long as the Node window the tests were written for; no engine code in the Node repository changes |
| DD7 | — | Node-parity tests (`*_node.rs`) keep comparing playlists, master playlists, inits, window segments and metadata with Node at W = 3 × TD (Node `extraWindowSegments` 0). Lookups of segments and parts no longer in the Rust window are taken out of the Node comparison and checked by the DD3 tests instead. The second `hls` set of `hls_node.rs` drops `extraWindowSegments` 2 and keeps `partTargetMs` 1000 | Node keeps 3 × TD after removal (F1); availability after removal is the approved difference (H2). Every other comparison stays |

## 3. Bound (H3, A1)

Real-time input; segment x starts at b, is listed at a = b + d (d ≤ S_max), is evicted when the newer complete segments
reach W, so the playlist that contains it is longest < W + S_max. Media deadline − a < S_max + W + S_max + M. The
playlist after x exceeds 3 × TD at the first part event after a + 3 × TD, so parts_unlisted_at < a + 3 × TD + P and
part deadline − a < 6 × TD + P + M. Purge at part events removes x at most P after its deadline. The oldest retained
media then started less than max(W + 3 × S_max, 6 × TD + S_max + P) + M + P before now. A timer at the exact deadline
would remove the last P (see A1).

## 4. Verification (each one kept because a requirement needs it)

| # | Check | Req | Why it cannot be dropped |
|---|---|---|---|
| V1 | Config: absent W → 3 × TD; W = 3 × TD − 1 rejected with the DD1 text; W 2147484 rejected; `extraWindowSegments` rejected as unknown key; a reload changing `windowSec` lists `hls.windowSec` as ignored | H1, H5 | Each is a stated rule of H1 / H5 |
| V2 | Window: W = 3 × TD lists the same segments as today (Node-parity tests unchanged for playlists); W above 3 × TD lists the newest complete segments reaching W (port of `extra_window_segments_keeps_more_segments` to `windowSec`) | H1 | Window by time is the root of H1 |
| V3 | Availability, fake clock, hand-computed deadlines: (a) W = 3 × TD, the part deadline dominates; (b) W much larger than 3 × TD, the media deadline dominates; (c) segments of 3 s with W 10 (longest playlist 12 s, not W); for each: segment and one part served at deadline, 404 at deadline + 1 ms | H2 | Proves both deadlines, the measured longest playlist and M |
| V4 | Bound: a real-time feed (fake clock, constant S, parts every P) of at least 10 × W; after every event the media held (window + open + retired) ≤ the DD4 bound; configs TD 4 / W 30 / S 2 (≤ 41.5 s) and TD 12 / W 36 / S 2 (≤ 80 s) | H3 | Proves on-time removal and the stated sizing rule |
| V5 | Regression: `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`, the `ci.yml` black-box list, the `e2e.yml` list with the DD6 Node commit, `recording_s3` | all | The change touches the store every output path uses |
| V6 | `docs/operations.md` §6 states the H3 rule (with DD4) and the real-time input assumption; §7 profile memory figures updated; `CHANGELOG.md` has an unreleased entry: `hls.windowSec` added, `hls.extraWindowSegments` removed (start fails), availability after removal changed | H3, H5 | Operators size memory and migrate configs from these |

## 5. For the user

| # | Item | Recommendation |
|---|---|---|
| A1 | DD4 removes a segment up to one part (P = 0.5 s) after its deadline, so the stated bound is H3 + P (GOP 2 s profile 41.5 s instead of 41 s, TD 12 80 s instead of 79.5 s, about 0.4 MB per 6.17 Mbit/s rendition). The alternative is a timer per rendition at the earliest deadline, with its clearing at removal, close and shutdown | Accept + P; H3 gets "+ P" |
| A2 | H1 says W is limited so that a derived deadline in ms stays within the timer limit; DD3 never sets a deadline as a timer, so the limit becomes W ≤ 2147483 (W in ms within 2147483647) | Accept; H1 wording follows DD1 |
| U1 | DD6 needs a commit in the Node repository and, for `e2e.yml` on GitHub, its push and a new pin here. Local runs need only the local commit | Commit locally in T4; push and pin after your approval |

## 6. Review log

Round 1 (2026-12-11): drafted by the main agent from the confirmed requirements; waiting for the user's review.
