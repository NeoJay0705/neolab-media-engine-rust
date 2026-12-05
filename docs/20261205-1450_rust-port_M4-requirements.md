# rust-port — M4 requirements check (recording upload and index)

Status: CONFIRMED by the user on 2026-12-05 (round 3).
- Round 1 asked Q1–Q3.
- Round 2: the user delegated every choice except requirement conflicts and cost. Q1–Q3 decided (§4).
- Round 3 applies the read-only review by review-agent-fable (findings F-01–F-09 and four "unnecessary" items). All were accepted after checking (§5).

No decision conflicts with a requirement or adds cost beyond the confirmed requirements.
Base: requirements `docs/20261204-1158_rust-port_requirements.md` §6 M4 (CONFIRMED), design `docs/20261204-1255_rust-port_design.md` (N1–N6, P1–P7), traceability `docs/20261204-1255_rust-port_traceability.md`. M4 adds no new requirement.
`node:` paths are relative to the Node engine repository at tag `v0.1.0`. The Node behavior is Node phase P10 (`node:docs/media-engine-core_P10-recording-dvr_design.md`).

## 1. What M4 is (plain words)

After M4 the Rust engine records what Node P10 records:
- The hook answers `record: true` for a stream. While the stream is live, the engine uploads each init segment and each complete segment of every rendition (parts are not uploaded) to object storage. It never deletes them. Live playback is unchanged (R4.9, R5.16).
- Storage is S3-compatible (AWS S3, or Google Cloud Storage through its XML API with HMAC keys) in production, or a local directory for development and tests (R5.17).
- Recording never affects the live stream. A failed upload is retried. Data waiting for upload is held in memory up to a limit. A segment that cannot be uploaded is dropped and reported. On shutdown, the engine keeps uploading for a bounded time (R5.18, R9.4). Nothing is persisted: segments not yet uploaded are lost in a crash (R9.5).
- The engine also writes index objects (JSON) that list every uploaded, dropped and gap segment. The last index object marks the recording complete, so a VOD playlist can be built from the index objects (R5.19).
- Metadata subscribers get `recording_init` / `recording_segment` messages (R7.3 P10). Metrics report recording values (R10.6).

Not in M4, the same as Node (R5.16):
- The engine does not serve recordings, DVR or VOD playlists. The playlist server builds those from the index objects.
- No deletion or lifecycle of objects, and no server-side encryption.
- No capacity measurement with recording on.

## 2. Scope (from the confirmed documents)

| # | Item | Source |
|---|---|---|
| S1 | Node requirements R4.9 (full), R5.16–R5.19, R7.3 (P10 recording messages), R9.4 (P10 flush on shutdown), R9.5 (P10: no persisted recording state; holds by construction, no test, as in Node), R10.6 (recording values) | traceability §3; `node:docs/media-engine-core_requirements.md:166,358` |
| S2 | Config: the full `recording.*` schema and `shutdown.recordingFlushTimeoutMs` are already parsed (M1). M4 removes the N6 start rejection of `recording.storage` | design N6, `src/config.rs:573-574` |
| S3 | Black-box acceptance: the 7 engine cases of `recording-process` and `e2e/recording-vod`. The `recording-process` case at line 75 calls Node's `callHook` in-process and never starts the engine, so it proves nothing about Rust. Its six hook bodies (`record` true, false, absent, `"yes"`, `1`, `null`) are verified as RT instead | requirements §6 M4; `node:test/recording-process.test.ts:74-92` |
| S4 | RT: `recorder` (20), `recording-hub` (5), `recording-storage` (20), `e2e/recording-s3` (5, against the local SeaweedFS service in Docker) | traceability §1 |
| S5 | DF: recording outputs (§4 Q2) | requirements S4 |

## 3. Verified facts (2026-12-05)

| # | Fact | Evidence |
|---|---|---|
| F1 | M3 is closed | `2d81707`; `docs/20261205-1142_rust-port_M3-transcode_report.md` status COMPLETE |
| F2 | Node source still to port: `recording/recorder.ts`, `recording/storage/` (`s3`, `dir`, `types`, `index`), and the recorder wiring at the seven `M4:` markers in `src/engine.rs` | `src/engine.rs:117,125,148,206,299,428,477`; `node:src/main.ts:42,55-68,78,82,99,120,153` |
| F3 | Already in Rust from M1: the hook `record` field and the `record_unsupported` rejection, `hub.recording`, the four recording metrics (gauges read 0), the recording config and its validation. Storage settings are already ignored at SIGHUP by the generic M2 reload diff | `src/rtmp/connection.rs:916-931`, `src/metadata/hub.rs:527,838`, `src/metrics/engine.rs:280-302,425-430`, `src/config.rs:1317-1393`, `src/reload/mod.rs:79` |
| F4 | Tools for the tests are present on this machine: Docker 29.1.3, the pinned image `chrislusf/seaweedfs:4.56` (the SigV4-validating S3 service used by Node V1), FFmpeg 6.1.1, Google Chrome | `docker version`, `docker image ls`, `ffmpeg -version` |
| F5 | The Node black-box files start the engine through `test/helpers/process.ts`, which supports `ENGINE_BIN` on `rust-port-harness`. Review found no assertion in `recording-process` or `e2e/recording-vod` that cannot pass against a non-Node binary | `node:test/helpers/process.ts:123` (harness branch) |
| F6 | Node tests GCS only by hand (operations document). The S3 signer is the same for GCS | P10 design §5 |
| F7 | The operations and metadata-protocol documents (G2) are planned for M5, not M4 | `docs/20261204-1255_rust-port_M1-tasks.md:26` |

## 4. Decisions (round 2, revised in round 3)

| # | Item | Decision | Reason (first principles) |
|---|---|---|---|
| Q1 | Scope of M4 | §1 as written | Requirements §6 M4 = Node P10. Anything more would be a new requirement and would break C3 |
| Q2 | Differential comparison of recording outputs | **Added.** Recording (`dir` storage, `record: true`) is turned on in two existing passthrough DF scenarios: **S6** (mid-stream resolution change; gives `init-1.mp4`, `initVersion` 1 and a discontinuity) and the M3 multitrack scenario with two aligned tracks (gives the `r<id>/` keys of a second rendition). Each run waits for the `complete` index and all recording messages before the engine stops. Compared after normalization (design §6.3 placeholders): (a) the set of **media** object keys (`init-*.mp4`, `seg-*.m4s`) with a `connectionId` placeholder; (b) their bytes (byte-identical); (c) index objects only through the union of their entries keyed by `(rendition, msn)` / `(rendition, version)`, with every field, and the top-level `complete`, `total`, `version`, `nodeId`, `streamId`, `bootId`, `connectionId`. `bootId` and `connectionId` must equal that side's `hello` / connection ids. On each side, every entry's `programDateTime` must equal that side's `segment_start.programDateTime` for the same `(rendition, msn)`. (d) Recording messages are taken out of the per-connection sequence and compared as a set without `rseq`. On each side, `rseq` must be 1..n in arrival order. Not compared, because they follow upload timing: index object keys and bytes, `seq`, the number of index objects and which one holds an entry, upload completion order, the `rseq` value of each message, and where the messages fall in the metadata sequence. Transcoding is not used: it adds FFmpeg timing and no recording rule. Gap entries come only from transcoder outages, which are timing-dependent, so RT covers them. Traceability §3 gets a DF entry in R5.16–R5.19 and in the M4 part of R7.1–R7.8 | Requirements S4 says the recording index must be equal Node vs Rust after normalization. Traceability is derived from the requirements, so it must cover S4. BB checks only structure (`node:test/recording-process.test.ts:133-172`, `node:test/e2e/recording-vod.test.ts:37-100`). RT feeds the recorder its own test streams. Nothing else checks `durationSec`, `initVersion`, `discontinuity`, `status`, the `programDateTime` link and the index `bootId` on a real engine run against Node. Cost is within the confirmed S4: one Node-repository task, the same kind as M3-T0a (hook key with `record`, wait before stop). A Node-vs-Node gate runs first |
| Q3 | Check against real AWS S3 or GCS | Not in M4 acceptance. The automatic check is SeaweedFS (validates SigV4), as in Node | Node P10 tests GCS by hand only (F6), so C3 asks for no more. A cloud check would also cost a bucket and keys from the user |

## 5. Review round 1 (review-agent-fable, read-only): decisions

| Finding | Decision |
|---|---|
| F-01 index objects in Q2 (a)/(b) cannot be equal | Accepted: (a)/(b) are limited to media objects; index objects are compared through (c) only |
| F-02 single-rendition scenario not named; S1 gives only constant fields | Accepted: S6 (checked `node:test/diff/diff.suite.ts:88`) |
| F-03 `rseq` follows completion order | Accepted: set without `rseq`; 1..n per side |
| F-04 `programDateTime` is normalized by the suite | Accepted: per-side link to `segment_start` |
| F-05 `bootId` / `connectionId` missing from (c) | Accepted |
| F-06 line-75 case does not start the engine | Accepted: S3 lists 7 BB cases; the six bodies are RT (checked `node:test/recording-process.test.ts:74-92`) |
| F-07 `M4:` markers are in `src/engine.rs` (seven) | Accepted: F2 |
| F-08 R9.5 (P10) missing | Accepted: S1 (checked `node:docs/media-engine-core_requirements.md:166`) |
| F-09 R7.3 row needs DF too | Accepted: Q2 |
| Unnecessary: S5 SIGHUP (done in M2), F2 sizing, Q1 restates §1, Q3 last sentence | Accepted: S5 moved into F3, sizing moved to the design, Q1 reduced to one line, sentence removed |
| Design-level notes (`dir` writes vs design N3 threads; remove the `recording.storage` RO start-rejection test) | Carried to the M4 design addendum |
