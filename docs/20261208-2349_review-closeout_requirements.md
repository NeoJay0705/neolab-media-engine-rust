# review-closeout — remaining review items (requirements)

Status: DRAFT rev 3 (user answers of §5 applied), waiting for user confirmation (2026-12-08).
Source: `docs/20261207-2237_engine-review_findings.md`, every item not covered by reliability-fixes (R1) or
memory-sizing (R2). Deployment context (confirmed by the user, `docs/20261208-1800_capacity-sizing_report.md`):
GCP, smallest instances as the scaling unit (`t2d-standard-2` CPU nodes, or `g2-standard-4` with one L4), RTMPS-only
public ingest behind a TCP proxy load balancer that passes TLS through to the engine (`nex-stream` repository,
`docs/stream-platform_S1-live-core_requirements.md` R4.1 and `_design.md` D15; the certificate key is RSA), playback
only through Shield + CDN, recording on and used by the application's VOD (`nex-stream` S4), 1080p sources, ladder
480p + 160p.

## 1. Rule

The user asked to handle all remaining items and to skip only those with high cost and low benefit, giving the reason
for the cost. Items are in scope when their cost is low (documentation, configuration, a small code change, one local
measurement) or their benefit is high. Documentation and measurement items keep Node `v0.1.0` parity. Code changes
take the Rust-native behavior where a requirement needs it (`AGENTS.md`, PC-1) and are marked below.

## 2. Requirements

| ID | Review items | Requirement | Benefit |
|---|---|---|---|
| R3.1 | M-4 | (a) Code, deviation from Node (needs user approval, §5 Q1): until a publish is admitted, a connection may buffer at most 64 KiB of incomplete RTMP messages, and a message above 64 KiB closes it as a protocol error; after admission the existing limit (2 × `rtmp.maxMessageBytes`) applies. (b) `docs/operations.md` gives the pre-admission worst case (`rtmp.maxConnections` × 64 KiB plus handshake buffers), the lower bound of `rtmp.maxMessageBytes` (the largest keyframe; a larger message closes the publisher), and the trade-off of a low `maxConnections` (idle sockets hold slots for `rtmp.idleTimeoutMs`). (c) The capacity report's node memory budget includes this term | High: public ingest; today memory held before authorization is bounded only by `maxConnections` × 16 MiB (default 1000) and the attacker's inbound rate × `idleTimeoutMs` (the idle timer is not refreshed by data before publish, `src/rtmp/connection.rs:326-329`) |
| R3.2 | D-5 (review §7 ranks 1–3) | Coverage-guided fuzz targets for all bytes a network peer controls: (1) RTMP connection level (bytes into a connection through handshake, chunk stream, AMF0 commands, aggregate messages, FLV / E-RTMP tags, codec configurations of AVC, HEVC, AV1, AAC and other source audio, and the media pipeline behind them); (2) PROXY v1/v2; (3) HTTP/1.1 request parsing plus HLS URL and query routing. Excluded with reason: rustls (external crate), control API JSON and metadata filters (behind bearer auth on a private listener), hook and S3 responses (trusted peers), the FFmpeg output reader (local child). A finding is any panic (also one caught by an existing `catch_unwind`, and arithmetic overflow, which fuzz builds check), any input that runs longer than 1 s, or buffered bytes above the bound asserted in the target. Seeds come from the existing test fixtures. Each target runs at least 15 minutes after the last fix with no finding; each finding is fixed so the input ends only its connection with a protocol error, and the input becomes a regression test in the normal `cargo test` suite. The fuzz crate is outside the main package and a stable build check keeps it compiling | High: panics in the handshake, chunk and PROXY paths are not caught and end the process (R1.3), so one crafted connection stops every stream on the node; panics in message dispatch and HTTP handlers close only the connection (`src/rtmp/connection.rs:510`, `src/http/server.rs:411`), but are still defects |
| R3.3 | I-9, C-5 | `docs/operations.md` states: readiness ignores free encoders (also an encoder limit of 0); encoder units per stream by source (H.264 + AAC: ladder size; HEVC/AV1 adds the compatibility rendition; non-AAC audio adds one); set `transcode.maxEncoders` from measured capacity and `rtmp.maxStreams` = floor(`maxEncoders` / units of the worst accepted source), or have the backend refuse sources that need more units; alert on `engine_transcode_encoders_limit` = 0; instance autohealing must use `/health/live`, not `/health/ready` (a full node is healthy); what happens when every node is full | High: with scale-out by small nodes, the load balancer otherwise sends publishes to a node that rejects them or closes them after admission (`limit_exceeded`) |
| R3.4 | I-5 | Measure on a 2-core stand-in for `t2d-standard-2` (engine and FFmpeg pinned to 2 cores, load tool and player on other cores) at the planned load (3 CPU-transcoded 1080p streams): HTTP playlist latency p99, part delivery delay, transcoder failures and FFmpeg speed, with FFmpeg at normal priority and through an `ffmpegPath` wrapper `exec nice -n 10 ffmpeg "$@"`. Ship criterion: p99 latency lower by at least 20 % with zero transcoder failures and FFmpeg speed ≥ 1.0×. If met, the repository ships the wrapper, documents it, and the R1.8 child-cleanup test passes with it; otherwise the documentation states the result. The documentation also states that FFmpeg inherits the engine's environment and cgroup | Medium–High: on 2 vCPU the single engine thread shares cores with x264 |
| R3.5 | M-5, C-4, C-10 | `docs/operations.md` §12 states: what a missing final index loses (the entries settled since the last index that reached storage: with healthy storage at most `recording.indexIntervalMs` plus the index write time; while index writes keep failing, everything since the last stored index); that `indexIntervalMs` above 60 s breaks the application's DVR edge bound and a shorter one multiplies the index objects its readers fetch, so the deployment keeps 60 s; size `recording.maxBufferBytes` inside the node memory budget; inits and index bodies are not counted against it; `recording.retryTimeoutMs` (not the buffer) limits the storage outage a recording survives, and time queued behind `maxConcurrentUploads` is not counted; a dropped segment shows as `recording_*` `dropped` and in `engine_recording_segments_dropped_total`; a dropped final index shows only in a log line, so the alert is log-based or a backend check for a recording without `"complete": true` (the application's `complete = false`, `nex-stream` S4 design RC9) | Medium: the application's VOD marks such a recording `complete = false` and lacks its unindexed tail (`nex-stream` S4 design §11); operators need the real bound and alert |
| R3.6 | I-8 | Measure locally the CPU and memory recording adds at the planned node load: the same run with and without recording to an S3-compatible store in Docker on other cores, reporting the `engine_process_cpu_seconds_total` delta and RSS; add the result to the capacity report. The local plain-HTTP store matches the deployment, where the engine uploads to a loopback `storage-proxy` sidecar that does the TLS (`nex-stream` S4 design RC17) | Medium: recording CPU was never measured |
| R3.7 | C-7, C-8 | `docs/operations.md` states: `engine_admissions_total{result="capacity"}` counts both `hook_busy` and `max_streams`; tell them apart by the `closed` event detail, the log line, or `engine_rtmp_connections` against `engine_rtmp_max_streams`; a slow admission hook causes immediate rejects, encoder reconnects and a `closed` event each, which can overflow `events.bufferSize` (a `seq` gap); size `hook.maxConcurrent` ≥ peak publish rate × `hook.timeoutMs` | Medium: autoscaling and alerting read these signals |
| R3.8 | I-1, I-3, I-6, I-7, I-10, I-11, C-3, C-6 | `docs/operations.md` covers: the three-resource sizing model with a pointer to the capacity report (I-1); one engine process per small node and pinning rules for larger hosts (I-3); one process per GPU and the per-host session sum (I-6); T4 has no AV1 decode and the GPU path has no software-decode fallback (I-7); a GPU failure after start is seen only when a session fails, and "limit 0" also applies to `cpu` (C-6); the Shield upstream idle timeout must be below the engine's 5 s keep-alive (I-10); §13 container section: `--ulimit nofile`, `--memory`, `--cpuset-cpus`, a pids limit, read-only root filesystem and dropped capabilities, probe examples, control and metrics bound to a private address, and a deployment config snippet with a finite `shutdown.maxDrainWaitMs` (I-11); a signal-drain exit drops the HLS store about 1 s after the last connection (C-3) | Low–Medium each, low cost |
| R3.9 | C-1 | The design notes list the threads besides the engine thread: tokio blocking pool for DNS of the hook and S3 clients and for the `dir` store, the log writer thread and the watchdog thread | Low, one paragraph |
| R3.10 | B-12 (TLS part) | Measure on the R3.4 2-core stand-in, with `rtmps.proxyProtocol` on as deployed: a load tool on other cores sends a PROXY v1 header and a ClientHello per connection, never completes the handshake, and closes. For an RSA-2048 and a P-256 certificate, and for TLS 1.3 and 1.2 (key-exchange group named), report engine CPU per ClientHello (`engine_process_cpu_seconds_total` delta ÷ count, full handshakes only; resumption does not help against a flood) and the ClientHello rate at which the part delivery delay of a live stream on the node exceeds one part target (500 ms). Also report the maximum rate one tool core can send. `docs/operations.md` §10 states the result, recommends the cheaper key type, and lists the exposure: `rtmp.maxConnections` limits concurrent sockets, not the rate; the handshake timeout is `rtmp.idleTimeoutMs`; there is no per-IP limit in the engine; the load balancer has no rate limit today. Pass: with the recommended key, one tool core cannot reach the stall rate. Otherwise the report says so and moving TLS handshakes off the engine thread becomes a new requirement (not in this one). Cross-repo follow-up if P-256 is recommended: `nex-stream` `deploy/base/certificate.yaml` key algorithm, with an encoder TLS compatibility check | Medium–High: every public RTMPS handshake runs on the single engine thread before any authentication (`src/rtmp/server.rs:530-535`) |

Not changed: engine defaults and `config.example.json` (pinned by `tests/config.rs:556`, R2.4).

## 3. Skipped (high cost, low benefit here)

| Review item | Cost | Why benefit is low here |
|---|---|---|
| B-7 HTTP write timeout, TCP keepalive | Code in the HTTP response path of every connection kind, new config keys, slow-reader tests | Viewers reach the engine only through Shield |
| B-11 unsigned upload payload | Changes the S3 signing contract (deviation); needs tests against GCS and S3 | About 1 MB/s of hashing per stream; small at 3–50 streams per node |
| B-12 synchronous bursts, code part (TLS handshakes off the engine thread, playlist cache, snapshot split) | A refactor of the TLS accept path, the HTTP and metadata paths, with parity tests | Few Shield clients and subscribers per node; the TLS flood exposure is measured first (R3.10) |
| I-4 FFmpeg thread keys | New config keys, command changes, a load test per encoder | Matters on hosts with 32 or more threads; the nodes have 2–4 vCPU |
| I-7 decode probe per codec (code part) | Probe redesign and GPU tests per codec | L4 decodes H.264, HEVC and AV1; the documentation part is in R3.8 |
| C-6 GPU loss detection (code part) | Periodic probe while running, new lifecycle event (contract addition) | One GPU per node; a failure shows in `engine_transcoder_failures_total` |
| C-10 recording repair tool | New tool that lists a connection's objects and parses each fMP4 segment to rebuild the missing index entries; `programDateTime`, `discontinuity` and `dropped` / `gap` entries (no object) cannot be recovered from the objects | The VOD already handles a missing final index (`complete = false`, accepted in `nex-stream` S4 design §11); the loss needs a storage failure or a crash at the end of a stream; R3.5 documents the bound and the alert |
| I-11 slim image without FFmpeg | Second Dockerfile target and release flow | All planned nodes transcode, so they need FFmpeg |
| M-7, M-8 small copies, allocator, RSS soak | Code changes or a soak run of many hours | Unmeasured; the R2.1 RSS alert would show growth |
| Review §7 ranks 4–12 (Kani, proptest models, TLA+) | New toolchains and a model per component, days each | Existing tests cover these; fuzzing (R3.2) covers the externally reachable code first |
| Cloud measurements (D-6 GPU node, real `t2d` speed) | GCP project and spend | Deferred by the user until the direction is clearer |

## 4. Acceptance (what must be shown)

| ID | Evidence |
|---|---|
| R3.1 | (a) Tests: before admission a 64 KiB + 1 message closes the connection with a protocol error and buffered bytes never exceed 64 KiB; after admission messages up to `maxMessageBytes` pass; existing suites (Rust tests and the Node black-box suite) pass. (b), (c) The doc statements exist with the formula and both lower bounds |
| R3.2 | Per target: run log with duration ≥ 15 min after the last fix, executions, corpus size, zero findings; list of findings with fix commit and regression test name; the stable build check passes |
| R3.3, R3.5, R3.7, R3.8, R3.9 | Each listed statement is present in the named document section and matches the code it cites |
| R3.4 | Measurement table for both runs with the four values; the ship decision follows the criterion; if shipped, the R1.8 test passes with the wrapper |
| R3.6 | Table with and without recording: engine CPU per stream, RSS; added to the capacity report |
| R3.10 | Table per key type and TLS version: engine CPU per ClientHello, stall rate, one-core tool rate; pass or fail by the R3.10 rule; the §10 statements |

## 5. User answers (2026-12-08)

1. R3.1 (a), the pre-admission 64 KiB limit (deviation from Node): approved.
2. Downloads for R3.2 (Rust nightly, `cargo-fuzz`) and R3.6 (MinIO image): approved.
3. Public ingest is RTMPS only. Plain RTMP sends the stream key in clear text; `nex-stream` already restricts plain
   RTMP to local development. B-12 is reconsidered: its TLS part becomes R3.10.
4. Recordings are used by the application's VOD: C-10 is reconsidered (R3.5, §3).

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
