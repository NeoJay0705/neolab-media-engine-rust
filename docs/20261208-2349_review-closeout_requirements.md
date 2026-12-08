# review-closeout — remaining review items (requirements)

Status: DRAFT rev 4 (third read-only review applied, §6), waiting for user confirmation (2026-12-08).
Source: `docs/20261207-2237_engine-review_findings.md`, every item not covered by reliability-fixes (R1) or
memory-sizing (R2). Deployment context (`docs/20261208-1800_capacity-sizing_report.md` and the application repository
`nex-stream`):

- Two engine pools (`nex-stream` S1 design D4): `pt` (passthrough, `transcode.encoder: none`) and `tc` (transcoding,
  `gpu` in `nex-stream`; the capacity report recommends small CPU nodes `t2d-standard-2` below about 25 streams per
  region, not yet chosen). Smallest instances are the scaling unit. 1080p H.264 + AAC sources (capacity report §1),
  ladder 480p + 160p.
- Public ingest is RTMPS only, through a TCP proxy load balancer that passes TLS and a PROXY v1 header to the engine
  (S1 requirements R4.1, design D15); the certificate key is RSA 2048.
- Playback only through the Shield, which builds its own upstream requests (S1 design :244, :260), then the CDN.
- Recording on, uploaded through a loopback `storage-proxy` sidecar (S4 design RC17), used by the application's VOD.

## 1. Rule

The user asked to handle all remaining items and to skip only those with high cost and low benefit, giving the reason
for the cost, and to keep only what each requirement needs. Documentation and measurement items keep Node `v0.1.0`
parity. Code changes are marked "PC-1 code change" (`AGENTS.md`: the requirement wins over parity).

## 2. Requirements

| ID | Review items | Requirement | Benefit |
|---|---|---|---|
| R3.1 | M-4 | (a) PC-1 code change, approved by the user: until a publish is admitted, a connection may hold at most min(64 KiB, `rtmp.maxMessageBytes`) of incomplete RTMP messages, and a larger message closes it as a protocol error. The limit switches to the existing one (2 × `maxMessageBytes`) when the publish is admitted, before the input buffered during the hook is processed. (b) `docs/operations.md` lists this as an approved difference and adds the pre-admission term to the §6 memory rule: `rtmp.maxConnections` × (64 KiB of incomplete messages plus the fixed parser, read, handshake and TLS buffers of a connection, value from the design) | High: public ingest; today memory held before authorization is bounded only by `maxConnections` × 16 MiB (default 1000) and the attacker's inbound rate over up to 3 × `rtmp.idleTimeoutMs` (PROXY, TLS and RTMP phases each have their own timer, `src/rtmp/server.rs:465-467,599-601`, `src/rtmp/connection.rs:326-329`) |
| R3.2 | D-5 (review §7 ranks 1 and 3) | Coverage-guided fuzz targets for the bytes an encoder controls: (1) an RTMP connection end to end (handshake, chunk stream, AMF0 commands, aggregate messages, FLV / E-RTMP tags, codec configurations of AVC, HEVC, AV1, AAC and other source audio, and the media pipeline behind them, with a stubbed admission); (2) PROXY v1/v2. A finding is any panic (also one caught by an existing `catch_unwind`, and arithmetic overflow), an input that runs far longer than its size explains, or incomplete-message bytes above the bound asserted in the target. The seed corpus has one complete publish session per listed codec. Each target runs at least 15 minutes after the last fix with no finding. Each finding is fixed so it no longer occurs (PC-1 code change): invalid input closes only its connection; valid input keeps its output (existing Rust tests and the Node black-box suite pass); the input becomes a regression test in `cargo test`. A stable build check keeps the targets compiling | High: panics in the handshake, chunk and PROXY paths are not caught and end the process (R1.3), so one crafted connection stops every stream on the node; panics in message dispatch close only the connection (`src/rtmp/connection.rs:510`) but are still defects |
| R3.3 | I-9, C-5 | `docs/operations.md` states: readiness ignores free encoders (also an encoder limit of 0); encoder units per stream (ladder size for H.264 + AAC; HEVC/AV1 adds a compatibility rendition at source resolution; non-AAC audio adds one); the hook request carries no codec, so sizing assumes the deployment's H.264 + AAC sources, and other sources get `limit_exceeded` when units are short or overload a CPU node otherwise; set `transcode.maxEncoders` from measured capacity and `rtmp.maxStreams` = floor(`maxEncoders` / units per stream), or route on free encoders as the application's capacity probe does; alert on `engine_transcode_encoders_limit` = 0; liveness and autohealing use `/health/live`, not `/health/ready` | Medium: the application already routes on free encoders and uses `/health/live` (S1 design D6); the rules are needed by any other deployment and for the cross-repo note in §5 |
| R3.4 | I-5 | Applies to CPU transcoding nodes (the capacity report's recommendation). Measure on a 2-core stand-in for `t2d-standard-2` at the planned load (3 CPU-transcoded 1080p streams, or fewer if the baseline has transcoder failures), each run repeated 3 times: part delivery delay and transcoder failures with FFmpeg at normal priority and at lower priority through an `ffmpegPath` wrapper. If the median part delivery delay p99 is lower by at least 20 % with zero transcoder failures, `docs/operations.md` §11 gives the wrapper (it must `exec` FFmpeg) and the R1.8 child-cleanup test passes with it; otherwise it states the result. It also states that FFmpeg inherits the engine's environment and cgroup | Medium–High on CPU nodes: the single engine thread shares 2 vCPU with x264 |
| R3.5 | M-5, C-4, C-10 | `docs/operations.md` §12 states: inits and index bodies are not counted against `recording.maxBufferBytes`, and index entries grow during an outage; `recording.retryTimeoutMs` (not the buffer) limits the storage outage a recording survives, and time queued behind `maxConcurrentUploads` is not counted; a missing final index loses the entries settled since the last index that reached storage (with healthy storage at most `recording.indexIntervalMs` plus the index write time; while index writes keep failing, everything since the last stored index); a dropped segment shows as `recording_*` `dropped` and in `engine_recording_segments_dropped_total`; a dropped final index shows only in a log line, so the alert is log-based or the application's `complete = false` (S4 design RC9) | Medium: the application's VOD lacks the unindexed tail of such a recording; operators need the real bound and the alert |
| R3.6 | I-8 | Measure locally the engine CPU and memory per recorded MB/s: the same passthrough run with and without recording to a local S3-compatible store, at a bitrate high enough to be above run noise; add the result to the capacity report with the value for the planned node loads | Medium: recording CPU was never measured |
| R3.7 | C-7, C-8 | `docs/operations.md` states: `engine_admissions_total{result="capacity"}` counts both `hook_busy` and `max_streams`; when `rtmp.maxStreams` ≤ `hook.maxConcurrent` only `max_streams` occurs (the full check runs first, `src/rtmp/connection.rs:827-830`), so a slow hook fills `maxStreams` with admitting connections (readiness `full`, `max_streams` rejects, one `closed` event each, which can overflow `events.bufferSize`); otherwise tell the two apart by the `closed` detail or the log line, and size `hook.maxConcurrent` ≥ peak publishes per second × `hook.timeoutMs` / 1000 | Medium: autoscaling and alerting read these signals |
| R3.8 | I-1, I-3, I-6, I-7, I-10, I-11, C-3, C-6 | `docs/operations.md`, one statement each: the three-resource sizing model with a pointer to the capacity report (I-1); one engine process per node, pinning only on shared hosts (I-3); one process per GPU (I-6); the GPU path has no software-decode fallback and T4 has no AV1 decode (I-7); a GPU failure after start is seen only when a session fails, and "limit 0" also applies to `cpu` (C-6); the Shield upstream idle timeout must be below the engine's 5 s keep-alive (I-10); §13: `--memory`, `--cpuset-cpus`, a pids limit, read-only root filesystem, dropped capabilities, probe examples, control and metrics bound to a private address, and a deployment config snippet with a finite `shutdown.maxDrainWaitMs` (I-11); a signal-drain exit drops the HLS store about 1 s after the last connection (C-3) | Low–Medium each, low cost |
| R3.9 | C-1 | `docs/architecture-overview.md` lists the threads besides the engine thread: tokio blocking pool for DNS of the hook and S3 clients and for the `dir` store, the log writer thread and the watchdog thread | Low, one paragraph |
| R3.10 | B-12 (TLS part) | Measure the engine CPU per non-resumed RTMPS ClientHello (sent after a PROXY v1 header, never completed) for an RSA-2048 and a P-256 certificate, and confirm for the recommended key the ClientHello rate at which the part delivery delay of a live stream on the node exceeds one part target (500 ms). `docs/operations.md` §10 states the key-type ratio (the absolute rate on the local host is about ± 30 % of a cloud node), recommends the cheaper key, and lists the exposure: `rtmp.maxConnections` limits concurrent sockets, not their rate; each phase times out after `rtmp.idleTimeoutMs`; there is no per-IP limit in the engine or the load balancer today. The user decides whether moving handshakes off the engine thread or a load-balancer limit becomes a follow-up | Medium–High: every public RTMPS handshake runs on the single engine thread before any authentication (`src/rtmp/server.rs:530-535`) |

Not changed: engine defaults and `config.example.json` (pinned by `tests/config.rs:556`, R2.4).

## 3. Skipped (high cost, low benefit here)

| Review item | Cost | Why benefit is low here |
|---|---|---|
| D-5 rank 2, HTTP/1.1 parser fuzzing | A second harness and differential checks against `httparse` | The Shield builds every upstream request itself, admits only plain paths and forwards no request headers (S1 design :244, :260); the listener is network-restricted with a bearer (`docs/operations.md` §1). Same reason as control JSON and B-7 |
| B-7 HTTP write timeout, TCP keepalive | Code in the HTTP response path of every connection kind, new config keys, slow-reader tests | Viewers reach the engine only through Shield |
| B-11 unsigned upload payload | Changes the S3 signing contract (deviation); needs tests against GCS and S3 | Hashing is small (R3.6 measures it) |
| B-12 other parts (TLS handshakes off the engine thread, playlist cache, snapshot split, FFmpeg spawn on the engine thread) | A refactor of the TLS accept path, the HTTP and metadata paths, with parity tests | Few Shield clients, subscribers and FFmpeg starts per node; the TLS exposure is measured first (R3.10) |
| I-4 FFmpeg thread keys | New config keys, command changes, a load test per encoder | Matters on hosts with 32 or more threads; the nodes have 2–4 vCPU |
| I-7 decode probe per codec (code part) | Probe redesign and GPU tests per codec | L4 decodes H.264, HEVC and AV1; the documentation part is in R3.8 |
| C-6 GPU loss detection (code part) | Periodic probe while running, new lifecycle event (contract addition) | One GPU per node; a failure shows in `engine_transcoder_failures_total` |
| C-10 recording repair tool | New tool that lists a connection's objects and parses each fMP4 segment to rebuild the missing index entries; `programDateTime`, `discontinuity` and `dropped` / `gap` entries (no object) cannot be recovered from the objects | The VOD already handles a missing final index (`complete = false`, accepted in `nex-stream` S4 design §11); the loss needs a storage failure or a crash at the end of a stream; R3.5 documents the bound and the alert |
| C-10 `dir` store (temp files, no fsync) | Code and tests in a store used only for development | Deployments use the S3 store |
| I-11 slim image without FFmpeg | Second Dockerfile target and release flow | One image serves both pools |
| M-7, M-8 small copies, allocator, RSS soak | Code changes or a soak run of many hours | Unmeasured; the R2.1 RSS alert would show growth |
| Review §7 ranks 4–12 (Kani, proptest models, TLA+) | New toolchains and a model per component, days each | Existing tests cover these; fuzzing (R3.2) covers the externally reachable code first |
| Cloud measurements (D-6 GPU node, real `t2d` speed) | GCP project and spend | Deferred by the user until the direction is clearer |

## 4. Acceptance (what must be shown)

| ID | Evidence |
|---|---|
| R3.1 | Tests: before admission a message above the limit closes the connection with a protocol error and incomplete-message bytes never exceed the limit; a publish command followed in the same write by a video message above 64 KiB is admitted and the message passes; after admission messages up to `maxMessageBytes` pass; existing Rust tests and the Node black-box suite pass. The doc statements exist |
| R3.2 | Per target: run log with duration ≥ 15 min after the last fix and zero findings; list of findings with fix commit and regression test name; the stable build check passes |
| R3.3, R3.5, R3.7, R3.8, R3.9 | Each listed statement is present in the named document section and matches the code it cites |
| R3.4 | Table of the 3 + 3 runs (part delivery delay p99, transcoder failures); the decision follows the rule; if the wrapper is documented, the R1.8 test passes with it |
| R3.6 | Table with and without recording: engine CPU and RSS per recorded MB/s; added to the capacity report |
| R3.10 | Table per key type: engine CPU per ClientHello; the stall rate for the recommended key; the §10 statements |

## 5. User answers and cross-repository notes (2026-12-08)

1. R3.1 (a), the pre-admission limit (deviation from Node): approved.
2. Downloads for R3.2 (Rust nightly, `cargo-fuzz`) and R3.6 (MinIO image): approved.
3. Public ingest is RTMPS only. Plain RTMP sends the stream key in clear text; `nex-stream` already restricts plain
   RTMP to local development. B-12 is reconsidered: its TLS part becomes R3.10.
4. Recordings are used by the application's VOD: C-10 is reconsidered (R3.5, §3).
5. Cross-repository notes for `nex-stream` (not part of this requirement): the capacity probe headroom (default 10
   encoder units) must not exceed `maxEncoders` of a small node (6 for 3 streams of the 480p + 160p ladder), or the
   node is never ready; `recording.indexIntervalMs` above 60 s breaks its DVR edge bound (S4 design RC10); if
   R3.10 recommends P-256, `deploy/base/certificate.yaml` changes and encoder TLS compatibility is checked.

## 6. Review record (review-agent-fable, read-only, 2026-12-08)

| # | Finding | Disposition |
|---|---|---|
| 1 | I-11 sub-parts missing | Accepted: R3.8; slim image to §3 |
| 2 | C-6, M-5, C-8 sub-parts missing | Accepted: R3.8, R3.5, R3.7 |
| 3 | I-5 environment and cgroup | Accepted: R3.4 doc sentence |
| 4 | Idle timer bounds held memory; overstated benefit | Accepted (verified `connection.rs:326-329`): R3.1 benefit reworded |
| 5 | No lower bounds; pre-admission limit as a small code change | Accepted: R3.1 (a) code option, (b) bounds |
| 6 | Encoder units differ for HEVC/AV1 and non-AAC sources | Accepted (verified `src/transcode/plan.rs:76-78,124-126`): R3.3 |
| 7 | Sizing direction inverted; encoder limit 0 | Accepted: R3.3 |
| 8 | Not every panic ends the process | Accepted (verified `connection.rs:463-481` uncaught, `:510` caught): R3.2 benefit and finding definition |
| 9 | Parser list incomplete | Accepted: connection-level and HTTP route targets, exclusions listed |
| 10 | Metric discriminators and `hook.maxConcurrent` formula | Accepted: R3.7 |
| 11 | C-1 thread list incomplete | Accepted: R3.9 |
| 12 | Final index drop only in a log line | Accepted: R3.5 |
| 13 | B-12 and public RTMPS | Accepted: §3 reason reworded, §5 Q3 |
| 14 | M-8 reason circular | Accepted: §3 |
| 15 | No acceptance section | Accepted: §4 |
| 16 | R3.2 terms undefined | Accepted: timeout, bound, seeds, overflow, run evidence |
| 17 | R3.4 no threshold | Accepted: ship criterion and core layout |
| 18 | R3.6 method | Accepted |
| 19 | `config.example.json` reading of I-11 | Accepted: deployment snippet in §13 |
| 20 | Capacity report budget | Accepted: R3.1 (c) |
| 21 | Wrapper must `exec` (R1.8) | Accepted: R3.4 |
| 22 | Autohealing on readiness cuts full nodes | Accepted: R3.3 |
| 23 | Fuzz targets rot outside CI | Accepted: stable build check in R3.2; the §7 properties (split invariance, `Content-Length` + `Transfer-Encoding`, AMF0 depth) are left to the design as target assertions |

Rev 3 review (review-agent-fable, read-only, 2026-12-08), on the changes for the user answers:

| # | Finding | Disposition |
|---|---|---|
| 1–3 | TLS on the engine thread, deployment facts, `indexIntervalMs` range: correct | No change |
| 4 | Final-index loss is not bounded by one interval when index writes fail | Accepted: R3.5 states the real bound; C-10 row reworded |
| 5 | More fields not recoverable | Accepted: C-10 row |
| 6–9 | R3.10 had no threshold, load shape, test conditions or exposure list | Accepted: R3.10 rewritten |
| 10 | Key type change is in `nex-stream` | Accepted: named cross-repo follow-up |
| 11 | Changing `indexIntervalMs` conflicts with S4 | Accepted: keep 60 s, documented |
| 12 | Recording TLS runs in the sidecar | Accepted: R3.6 |
| 13 | `complete = false` exists in S4 | Accepted: R3.5 cites it |
| 14 | Stale row 13, §4 order | Accepted: this note; §4 reordered. Row 13 is superseded by §5 item 3 and R3.10 |

Rev 4 review (review-agent-fable, read-only, 2026-12-08), necessity, correctness, completeness, consistency:

| # | Finding | Disposition |
|---|---|---|
| 1, 2 | R3.1 (b) lower bounds and (c) not needed with (a) | Accepted: removed; term goes into the §6 memory rule |
| 3 | Fuzz layout and evidence details belong in the design | Accepted |
| 4 | HTTP framing is not peer-controlled in this deployment | Accepted (verified S1 design :244): moved to §3 |
| 5 | R3.4: engine playlists unused, speed criterion implied, wrapper as a doc snippet | Accepted |
| 6 | R3.10: TLS 1.2 dimension and tool-rate rule not needed | Accepted: user decides the follow-up |
| 7 | R3.5: buffer sizing already documented; 60 s rule belongs to `nex-stream` | Accepted: §5 item 5 |
| 8 | `hook_busy` cannot occur when `maxStreams` ≤ `hook.maxConcurrent` | Accepted (verified `connection.rs:827-830`) |
| 9 | R3.8 items already documented or one sentence | Accepted: `--ulimit nofile` removed, one statement each |
| 10 | R3.6 placement is design | Accepted |
| 11 | The hook request has no codec | Accepted (verified `src/admission/hook.rs`): clause removed |
| 12 | Three phase timers before publish | Accepted (verified `server.rs:465-467,599-601`) |
| 13 | Formula understates fixed buffers | Accepted: R3.1 (b) |
| 14 | `nex-stream` pools: `pt` passthrough, `tc` GPU | Accepted: context, R3.4 conditional, I-11 reason |
| 15 | Application already routes on free encoders; headroom 10 vs `maxEncoders` 6 | Accepted (verified S1 design D6): R3.3 benefit Medium, §5 item 5 |
| 16 | Formula units; "non-resumed" | Accepted |
| 17 | Sizing assumes H.264 + AAC | Accepted: R3.3 |
| 18 | Limit switch point; pipelined publish | Accepted (verified `connection.rs:850-853`): R3.1 (a), §4 |
| 19 | Seed corpus must reach the codec parsers | Accepted |
| 20 | `dir` store, FFmpeg spawn, index growth not dispositioned | Accepted: §3 rows, R3.5 |
| 21 | Approved-differences list; name the design doc | Accepted |
| 22 | Fix rule wrong for valid input; mark PC-1 | Accepted: R3.2 |
| 23 | Consistency with R1, R2 | No change |
| 24 | R3.4 baseline at the failure margin; noise | Accepted: fewer streams if needed, 3 runs, median |
| 25 | Recording hashing below noise at 3 streams | Accepted: per recorded MB/s at a visible bitrate |
| 26 | Legitimate clients unaffected | No change |
| 27 | Local host vs cloud | Accepted: ratio is the result |
