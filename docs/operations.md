# Media Engine Core — Operations Notes

Living document for deployment of the Rust engine. Its behavior is the Node engine's `v0.1.0` except the approved differences of `docs/20261204-1158_rust-port_requirements.md` §5 (D1 metrics, D2 container), the TLS key types of §10 and the reliability fixes of `docs/20261207-2300_reliability-fixes_requirements.md` (R1: non-blocking log queue, exit on uncaught errors, shutdown watchdog, fd limit and backlog, timer key bounds, monotonic durations, FFmpeg children dying with the engine) and the pre-admission RTMP message limit of `docs/20261208-2349_review-closeout_requirements.md` R3.1 (§6).
`node:` paths refer to the Node engine repository (`github.com/NeoJay0705/neolab-media-engine`) at commit `79cc9a9` (branch `rust-port-harness`; its engine source is tag `v0.1.0`, and its tests and load tools start this engine through `ENGINE_BIN`). Design references: `node:docs/media-engine-core_P2-lifecycle-control_design.md`, `node:docs/media-engine-core_P3-metadata-stream_design.md`, `node:docs/media-engine-core_P5-ops-hardening_design.md`, `node:docs/media-engine-core_P9-abr-ertmp_design.md`.

## 1. Listeners

| Listener | Config | Default port | Callers | Protection |
|---|---|---|---|---|
| RTMP ingest | `rtmp` | 1935 | Encoders, through the L4 LB | Admission hook (fail closed) |
| RTMPS ingest (optional) | `rtmps` (absent = off) | 443 | Encoders, through the L4 LB | TLS + admission hook |
| Media HTTP(S) | `http`, `http.tls` (absent = cleartext) | 8080 | The Shield only | Network restriction + `http.shieldSecret` bearer (absent = check off, warned at start; set it in production) |
| Control | `control` | 8090 | Backend, playlist servers, L4 LB / orchestrator probes | Private network only; `/v1/metadata/subscribe` requires `metadata.secret` bearer; other `/v1/*` require `control.secret` bearer; `/health/*` has no credential |
| Metrics | `metrics` (`enabled` default `true`; `host` default `0.0.0.0`; `port` default 9464, 0 = ephemeral) | 9464 | Prometheus scraper | **Internal network only, no authentication.** `GET /metrics` only (Prometheus text format 0.0.4); stays up while draining; `metrics.enabled: false` = no listener |

Media HTTP keep-alive: an idle keep-alive connection is closed after 5 s (fixed, as Node). Set the Shield's upstream idle timeout below 5 s (or let it retry an idempotent `GET` on a connection closed by the engine), otherwise a request sent on a connection the engine is closing fails.

Advertise the addresses the private services can reach in `advertise.mediaUrl` and `advertise.controlUrl`; they are sent in `node_up` (with `endpoints.metadata`, the subscribe URL on the control listener).

Metrics keys: `metrics.enabled` (boolean), `metrics.host` (non-empty string), `metrics.port` (integer 0–65535); the section is optional. A bind failure exits with code 1, like the other listeners. Metric names and definitions: `node:docs/media-engine-core_P4-observability-loadtest_design.md` §3, `node:docs/media-engine-core_P5-ops-hardening_design.md` §6, `node:docs/media-engine-core_P7-credential-reload_design.md` and `node:docs/media-engine-core_P9-abr-ertmp_design.md` §5. This engine does not export the Node-only metrics `engine_event_loop_active_seconds_total`, `engine_event_loop_idle_seconds_total` and the `engine_memory_bytes` types `heap_used`, `heap_total`, `external` and `array_buffers` (`rss` is exported); a node is saturated when its CPU utilization from `engine_process_cpu_seconds_total` exceeds 0.8.

PROXY protocol: `rtmp.proxyProtocol` / `rtmps.proxyProtocol` (default `false`). Enable it only when the L4 LB sends a PROXY v1 or v2 header on **every** connection to that listener; then a connection without a valid header is closed, and the header's client address is the source address sent to the admission hook and logged. LB health checks that send a v2 `LOCAL` header are accepted.

## 2. Secrets

| Secret | Direction | Used for |
|---|---|---|
| `hook.secret` | engine → backend | Admission hook and lifecycle events (`Authorization: Bearer`) |
| `control.secret` | backend → engine | Control API |
| `http.shieldSecret` | Shield → engine | Media output |
| `metadata.secret` | playlist server → engine | Metadata subscription |

Secrets live only in the config file; they are never logged. Use `config.example.json` as a template; never commit a real config.

`control.secret`, `metadata.secret` and `http.shieldSecret` accept one string or an array of strings; any listed value is accepted. `hook.secret` is one string.

Rotation without restart (`SIGHUP` re-reads the config file, design `node:docs/media-engine-core_P7-credential-reload_design.md`):
- Inbound secret: add the new value next to the old one → `SIGHUP` → move the callers to the new value → remove the old value → `SIGHUP`.
- `hook.secret`: make the backend accept both the old and the new value → change it → `SIGHUP` (later hook calls and event deliveries, including retries of queued events, use the new value) → the backend drops the old value.

A reload is all-or-nothing: an invalid config, certificate or key (including the key types of §10) keeps every running value (log `config reload failed`). Other changed keys, and enabling or disabling RTMPS, HTTP TLS or the Shield check, are not applied (log `config reloaded` at `warn` with `ignored` key names); they need a restart (drain first). Open connections, including metadata subscriptions, are not affected by a reload.

## 3. Health and draining

- Liveness: `GET /health/live`. Readiness: `GET /health/ready` — 503 `{"error":"draining"}` while draining, else 503 `{"error":"full"}` while the stream count is at `rtmp.maxStreams`, else 200. Point the L4 LB health check at readiness so a draining or full engine stops receiving new publishes. Readiness does not look at free transcoding encoders (also not at an encoder limit of 0, §8): size `rtmp.maxStreams` from them (§6) or route on `engine_transcode_encoders_limit` − `engine_transcode_encoders_in_use` as an external capacity check. Use liveness, not readiness, for restarts and instance autohealing: a full or draining engine is healthy, and restarting it cuts its streams. When every node is full or draining, new publishes are rejected (scale out, §8).
- API drain: `PUT /v1/node/draining {"draining": true|false}`. The process keeps running until the backend leaves draining.
- Signal drain (SIGTERM or SIGINT): new publishes are rejected; the process exits when the connection count reaches 0, or when `shutdown.maxDrainWaitMs` expires (absent = unlimited), then (with recording) waits up to `shutdown.recordingFlushTimeoutMs` for recording uploads, sends pending metadata and ends every subscription for up to `shutdown.flushTimeoutMs`, closes the listeners, and flushes events for up to `shutdown.flushTimeoutMs`. Repeated signals are ignored; use SIGKILL to stop at once (events are lost). The engine exits soon after the last connection closes, so the HLS output of the last streams is not kept for `hls.retentionMs` as on a running engine: when the listeners close, held playlist requests get 404, open HTTP connections get at most 1 s, and later requests fail to connect; players behind live lose the end of those streams (Node behaves the same). The signal handlers are installed before the first `listening` log line, so a signal sent after that line always takes this path.
- Shutdown watchdog: once the drain wait is over, the steps above must finish within (`recordingFlushTimeoutMs` with recording) + 2 × `flushTimeoutMs` + 2 s; otherwise the engine logs `shutdown deadline exceeded` (`error`) and exits with code 1 after at most 1 s of log flush.
- **Orchestrator termination grace period ≥ `maxDrainWaitMs` + 2 × `flushTimeoutMs` + 3 s (+ `recordingFlushTimeoutMs` with recording).** With an unlimited drain wait, the grace period decides when live streams are cut.
- Uncaught error: a panic that escapes any engine task ends the process with the log line `uncaught error` (`error`, field `error`), the stderr line `error: uncaught error: <message>` and exit code 1. Let the orchestrator restart it; the new process has a new `bootId`.

## 4. Events

- `POST events.url` with `{ "events": [...] }`, at least once, in `seq` order, one request at a time. The backend de-duplicates by `(nodeId, bootId, seq)`.
- A `seq` gap means events were dropped (buffer `events.bufferSize`); reconcile with `GET /v1/connections`. A new `bootId` means the node restarted and its old connections are gone.

## 5. Metadata stream

- Protocol: `docs/metadata-protocol.md` (the contract for playlist servers). `POST /v1/metadata/subscribe` with `{"streamIds": [...]}` or `{"shard": {"k": k, "n": n}}`. One subscription per playlist-server instance and engine; re-subscribe to change the filter.
- Heartbeat: `metadata.heartbeatIntervalMs` (default 5000) when nothing else was written; subscribers treat 3 intervals of silence as a dead subscription. Keep any LB or firewall idle timeout on this path above the interval.
- Subscriptions stay available while draining. A subscriber that makes no progress while its backlog is over 1 MiB is disconnected after `metadata.noProgressTimeoutMs`; it re-subscribes and gets a new snapshot.
- `metadata.batchMaxMessages` / `metadata.batchMaxWaitMs` (N/T) default to 100 / 1 ms, chosen from the P4 measurements of the Node engine (`node:docs/media-engine-core_P4-observability-loadtest_report.md`). A larger T lowers the batch rate a playlist server must handle at the cost of up to T ms of added metadata latency; the engine-side cost did not depend on T.

## 6. Limits

| Key | Default | Effect when reached |
|---|---|---|
| `rtmp.maxConnections` | 1000 | Open RTMP + RTMPS TCP sockets (any state). A new socket is closed at once (no `connectionId`, no event); counted in `engine_rtmp_tcp_rejected_total`. At start the engine raises its soft open-file limit to the hard limit (an unlimited hard limit gives 1048576); the hard limit must cover `maxConnections` + media HTTP connections + subscriptions + hook, event and upload requests + 2 + outputs per transcoding session. All TCP listeners use a listen backlog of 1024 (lowered by the kernel to `net.core.somaxconn`). Accept errors (for example `EMFILE`) are logged at most once per 5 s per listener, with `count` |
| `rtmp.maxStreams` | absent = unlimited | Admitting or admitted connections. A new publish is rejected before the hook (`closed` reason `rejected`, log detail `max_streams`); readiness reports `full`. Set it from the memory rule below and a capacity measurement on the target hardware (`ENGINE_BIN=<engine binary> npm run loadtest` in the Node repository, `node:tools/loadtest/README.md`; reference figures: `docs/20261204-2100_rust-port_M1-comparison_report.md`) |
| `hook.maxConcurrent` | 100 | Admission hook calls in flight. A new publish is rejected before the hook (`rejected`, detail `hook_busy`). The `rtmp.maxStreams` check runs first, and admitting connections count as streams, so with `maxStreams` ≤ `maxConcurrent` this limit is never reached. Otherwise size it ≥ peak publishes per second × `hook.timeoutMs` / 1000 |
| `rtmp.maxMessageBytes` | 8388608 | Longest RTMP message; a longer one closes the connection with `protocol_error`. Incomplete messages of a connection may hold up to 2 × this value. Until a publish is admitted both limits are min(65536, this value) (R3.1, a difference from Node `v0.1.0`): clients send only commands and metadata before admission, and media before admission already closes the connection. Must cover the largest keyframe of an accepted source |
| `rtmp.maxIngestBitrate` / `rtmp.ingestBitrateWindowSec` | 20000000 bit/s / 10 s | Average ingest bitrate of one connection over the window. The connection is closed with reason `limit_exceeded`. Raise it for 4K sources; `0` disables it (then the memory rule below has no bitrate bound) |

Memory. The HLS data of one rendition is shared by all its viewers; per rendition it is at most bitrate / 8 × (6 × TD + (3 + `hls.extraWindowSegments`) × S), where TD is `hls.maxSegmentDurationSec` and S the segment length in seconds (about the keyframe interval, at least `hls.segmentTargetMs` / 1000). Container memory limit ≥ (0.2 GB engine base + `rtmp.maxStreams` × the HLS data of a stream's renditions + the same for closed streams kept for `hls.retentionMs` (not counted by `maxStreams`; budget the reconnects expected within it) + `recording.maxBufferBytes` when recording is on + one FFmpeg process per transcoded stream) × 1.2. Size with the highest bitrate you accept and set `rtmp.maxIngestBitrate` to it; otherwise the bound does not hold. Examples for one 6.17 Mbit/s rendition with 2 s segments: TD 12 (default) about 60 MB, TD 4 (GOP 2 s profile, §7) about 23 MB. Measured transcoding stream (TD 4, `transcode.encoder` `cpu`, 1080p60 source at 6 Mbit/s, ladder 720/480/360/160 at 2.5/1.2/0.7/0.3 Mbit/s, 30 fps): engine 46 MB, one FFmpeg process 161 MB; measure FFmpeg for the production encoder and ladder on the target host. Keeping old segments on disk instead was evaluated and not adopted (`docs/20261208-1500_memory-sizing_requirements.md` R2.5). Connections that have not published add at most `rtmp.maxConnections` × about 200 KB, so about 200 MB at the default 1000; include it in the engine base. Measured, plain or RTMPS: an idle connection about 62–70 KB, one holding a 64 KiB incomplete message about 130 KB; a client that raises its chunk size can keep one more unparsed chunk of up to 64 KiB (not measured, about 65 KB more). Such a connection is closed after `rtmp.idleTimeoutMs` per phase (PROXY header, TLS handshake, RTMP), so it can hold its slot for up to 3 × `idleTimeoutMs`; a low `maxConnections` makes the slots easier to exhaust.

Sizing. A node has three limits: CPU (engine thread; FFmpeg on transcoding nodes), memory (rule above) and network send (rendition bitrates × (pulling Shields + 1 with recording)). Set `rtmp.maxStreams` from the lowest of the three. Measured figures and per-instance values: `docs/20261208-1800_capacity-sizing_report.md` (transcoding, GCP), `docs/20261204-2100_rust-port_M1-comparison_report.md` (passthrough). Run one engine process per node or container. On a shared larger host, give each process its own cores (cpuset, not a CPU quota: a quota throttles the single engine thread) with its own ports and `nodeId`, and keep NIC interrupts off those cores.

Transcoding nodes. Encoder units per stream: one per transcoded ladder entry below the source height; an HEVC or AV1 source adds one (the H.264 compatibility rendition at source resolution); non-AAC source audio adds one. The admission hook request carries no codec, so size for the sources you accept: `transcode.maxEncoders` from the measured capacity, and `rtmp.maxStreams` = floor(`maxEncoders` / units per stream of the most expensive accepted source). A source that needs more units than are free is closed after admission with `limit_exceeded`, detail `transcode_capacity`. Example: 480p + 160p ladder, H.264 + AAC sources, 3 streams per node: `maxEncoders` 6, `maxStreams` 3.

## 7. Ingest timestamps

| Key | Default | Effect |
|---|---|---|
| `rtmp.timestampToleranceMs` | 100 (integer 0–1000) | A backward timestamp step up to this value is corrected (video moved forward by 1 ms keeping its presentation time, audio held); a larger one starts a discontinuity |
| `rtmp.timestampJumpMs` | `min(5000, hls.maxSegmentDurationSec × 500)` | A forward step above this value starts a discontinuity (same init segment unless the codec configuration changed; `programDateTime` re-anchored). Must be greater than the tolerance and less than `hls.maxSegmentDurationSec × 1000` |

Keyframe interval. A keyframe ends a segment only when the segment is at least `hls.segmentTargetMs` long (less half a frame). A segment that would pass `hls.maxSegmentDurationSec` (TD) closes the connection with `protocol_error`, detail `segment_too_long`; so does a first keyframe after a discontinuity that comes later than TD. A keyframe interval up to TD − `segmentTargetMs` / 1000 is always safe, up to TD only when strictly periodic. Forward timestamp steps up to `rtmp.timestampJumpMs` stay in the segment and lengthen it. Transcoded renditions take their keyframes from the source. Encoder settings for a 2 s interval: OBS: Settings › Output, Output Mode "Advanced", Streaming tab, Keyframe Interval 2 s (with a custom server OBS applies no service setting, and the encoder default is 250 frames = 8.3 s at 30 fps for x264, NVENC and AMD); PRISM Live Studio mobile: 2 s by default.

GOP 2 s profile, for deployments where every encoder sends a 2 s keyframe interval: `hls.maxSegmentDurationSec` 4, `hls.segmentTargetMs` 1000, `rtmp.timestampJumpMs` 900, with `hls.partTargetMs` 500 and `rtmp.timestampToleranceMs` 100 kept at their defaults (a larger `partTargetMs` lets a forward step below it lengthen a segment further). A 2 s encoder is then not closed with ± 1 frame of keyframe jitter, an extra keyframe anywhere in a GOP (scene switch) or a forward timestamp step up to 900 ms, also combined (`tests/gop2s_profile.rs`, 10–60 fps). Effects: HLS memory about 23 instead of 60 MB per 6.17 Mbit/s rendition (§6); TARGETDURATION 4, so non-LL players start about 12 s instead of 36 s behind live and the hold timeout is 12 s; a keyframe interval above 3 s may be closed, above 4 s always; a 1 s interval gives 1 s segments; forward steps above 900 ms start a discontinuity, and the first keyframe after any discontinuity must come within 4 s instead of 12 s; a multitrack track is removed (`backlog`) after 4 s of held frames. `hls.*` and `rtmp.timestampJumpMs` are not reloadable: apply the profile by a restart (drain first, §3).

The 32-bit RTMP timestamp wrap is continuous. Accepted encoder variants: digest handshake, aggregate messages, AMF3 commands with a leading 0 byte, HE-AAC / HE-AAC v2 signalling. Verified with test clients and FFmpeg. Device-tested on the Node engine: PRISM Live Studio on iOS (publish, camera switch, background and return; retested after the P8 part-duration fix: every part ≤ `PART-TARGET`, non-final parts ≥ 85 %, no `part_exceeds_target`). Device-tested on the Rust engine `v0.2.0` (2026-12-09, `abr` over RTMPS with a 720/480/360p CPU transcoding ladder, default config, `docs/20261209-1500_release-v0.2.0_tasks.md`): PRISM Live Studio 3.13.2 on iOS 18.0.1 (iPhone 11; 1080×1920 30 fps H.264 + AAC; keyframe gap median 2.0 s, 1.0 s near the start; camera switch with no gap, discontinuity or forward step above 35 ms; a 15 s background closed by `rtmp.noMediaTimeoutMs` and reconnected as a new connection) and OBS Studio 32.2.0 on Linux (looped 1080p30 file, x264; keyframe gap 4–8 s at the default setting, 2.0 s at 2 s); no transcoder failure, no `part_exceeds_target`. Under the GOP 2 s profile the OBS default would be closed; PRISM and OBS at 2 s would not. With the default `segmentTargetMs` 2000, a 2 s encoder whose keyframe comes a frame early gives a 4 s segment (PRISM: about one segment in four; OBS at 2 s: none). Not device-tested: Streamlabs, Android encoders.

A mobile encoder in the background keeps the connection open but sends no media. `rtmp.noMediaTimeoutMs` (default 10 s) then closes it, and the app reconnects as a new connection when it returns. (PRISM 3.13.2: reconnect about 5 s after the return.) To keep a short background period on one connection, raise `rtmp.noMediaTimeoutMs` above it. Every timer key in ms accepts at most 2147483647 (about 24.8 days; `hls.maxSegmentDurationSec` at most 715827); a larger value fails the config check. On return the stream continues on the same connection, after a discontinuity when the encoder's timestamps jumped by more than `rtmp.timestampJumpMs` (as PRISM's do); a pause longer than `rtmp.stallTimeoutMs` also emits `stalled` and `recovered` events.

## 8. Alerts

Every metric below maps to an action. No metric label carries a `connectionId` or `streamId`.

| Metric | Alert | Action |
|---|---|---|
| `engine_admissions_total{result="hook_error"\|"hook_timeout"}`, `engine_hook_duration_seconds` | Hook failures, or hook latency rising | Check the backend admission hook |
| `engine_rtmp_connections` / `engine_rtmp_max_streams`, `engine_admissions_total{result="capacity"}` | Near or at the stream limit | Scale out. `capacity` counts both `max_streams` and `hook_busy` rejects; tell them apart by the `detail` field of the `connection closed` log line (the `closed` event has no detail), or by `engine_rtmp_connections` at `engine_rtmp_max_streams`. A slow hook fills `maxStreams` with admitting connections: readiness reports `full`, publishes are rejected, each with a `closed` event, and encoder reconnects repeat this, which can overflow `events.bufferSize` (a `seq` gap, §4); check `engine_hook_duration_seconds` first |
| `engine_rtmp_tcp_rejected_total` | Any sustained increase | Look for a connection flood |
| `engine_events_dropped_total`, `engine_event_delivery_failures_total` | Any drop, or sustained failures | Check the backend event endpoint; the backend reconciles with `GET /v1/connections` |
| `engine_connections_closed_total{reason="protocol_error"\|"timeout"\|"limit_exceeded"}` | Spikes | Check encoders or the network |
| `engine_http_responses_total{code=~"5.."}`, `{code="401"}` | Spikes (health endpoints are not counted) | 5xx: check load; 401: check the Shield / subscriber credentials |
| `engine_config_reloads_total{result="failure"}` | Any increase | Fix the config file or certificate files (see the `config reload failed` log line) and send `SIGHUP` again |
| `engine_transcode_encoders_in_use` / `engine_transcode_encoders_limit`, `engine_admissions_total{result="transcode_capacity"}` | Near or at the limit; limit 0 while `encoder` is not `none` | Scale out transcoding nodes; limit 0 means the encoder probe failed (log `transcode encoder probe failed`; `gpu`: driver or device, `cpu`: FFmpeg missing). Readiness stays 200 meanwhile (§3). A GPU failure after the start is seen only when sessions fail (`engine_transcoder_failures_total`); the probe then retries every `gpuProbeIntervalMs` |
| `engine_transcoder_failures_total`, `engine_transcoder_restarts_total` | Sustained increase | See the `transcoder session failed` log lines (cause and FFmpeg stderr); a GeForce session-limit error means `maxEncoders` is too high |
| `engine_recording_segments_dropped_total` | Any increase | Check object storage and the node network; the dropped segments are gaps in the recording |
| `engine_recording_upload_failures_total` | Sustained increase | Check storage credentials, quota and network (see the `recording` warning log lines) |
| `engine_recording_buffer_bytes` / `engine_recording_buffer_limit_bytes` | Near the limit | Check storage latency or node upload bandwidth; scale out |
| `engine_memory_bytes{type="rss"}` | Above the engine estimate: the §6 rule without the FFmpeg term and without the × 1.2 margin (about 83 % of the engine's share of the limit) | Lower `rtmp.maxStreams` or scale out; FFmpeg processes are not in this metric, so also alert on the container memory |
| `engine_log_lines_dropped_total` | Any increase | The log reader (container log driver, journald, pipe) did not keep up; check it and its disk (§9) |

## 9. Logs

JSON lines on stdout. `log.level` (default `info`; `debug`, `info`, `warn`, `error`) sets the minimum level. Every close of a connection that has a `connectionId` logs one `connection closed` line with `connectionId`, `streamId`, `reason`, `detail`, `remoteAddress` and `durationMs` (`warn` for `protocol_error` and `limit_exceeded`). Closes before a `connectionId` exists and per-command RTMP logs are at `debug`.

Log writes never block the engine: lines go through a queue of 8 MiB to a writer thread. When stdout does not accept output and the queue is full, new lines are dropped and counted in `engine_log_lines_dropped_total`; when output flows again one `warn` line `log lines dropped` with `count` follows. At exit the engine waits up to 1 s for queued lines.

Durations (timeouts, retry limits, back-off, grace periods, `durationMs`) use a monotonic clock, so a wall-clock step does not change them; timestamps (`ts`, `PROGRAM-DATE-TIME`, event and index times) use the wall clock.

## 10. TLS

Certificates and keys are read at start; an unreadable or invalid file stops the start (exit code 1). RSA keys shorter than 2048 bits and EC P-521 keys are not supported: the start fails with `<listener>: keyPath <path> is not a valid private key`, and a `SIGHUP` reload with such a key fails the same way (the running certificate stays). Use RSA ≥ 2048, P-256, P-384 or Ed25519. An ECDSA P-256 certificate (Let's Encrypt) was accepted by PRISM Live Studio 3.13.2 on iOS 18.0.1 and OBS Studio 32.2.0 on Linux (2026-12-09). To replace a certificate, update the files (or `certPath` / `keyPath`) and send `SIGHUP`: new TLS connections use the new certificate, open ones keep theirs. Enabling or disabling TLS on a listener requires a restart.

Handshake cost. TLS handshakes run on the single engine thread, before any authentication. Measured engine CPU per ClientHello (TLS 1.3, X25519, `docs/20261208-1800_capacity-sizing_report.md` §9): about 0.74 ms with an RSA-2048 certificate and 0.22 ms with P-256 (3.5 times less); the thread saturates at about 1.7 k (RSA) and 7.4 k (P-256) ClientHellos per second on the test host, and one client core can send about 7 k per second. Prefer a P-256 certificate for public RTMPS. Exposure: `rtmp.maxConnections` limits open sockets, not their rate; each phase times out after `rtmp.idleTimeoutMs`; neither the engine nor a TCP proxy load balancer limits connections per client address. In the measurement a saturating flood raised the source part lag p99 of one live stream to about 250 ms (RSA) and 50 ms (P-256), not to a stall; with more streams per node the effect is larger. Failed handshakes are logged only at `debug` (one `tls handshake failed` line per connection), not at the default `info` level.

## 11. Transcoding and E-RTMP (P9)

Ingest accepts E-RTMP H.264, HEVC and AV1 (also legacy FLV codec id 12 HEVC), E-RTMP multitrack (each video track is a rendition) and Opus, FLAC and AC-3 audio (transcoded to AAC). HDR (PQ/HLG) closes with `protocol_error`, detail `hdr_unsupported`. The engine serves `live/<cid>/master.m3u8` (renditions under `r<id>/`); the metadata protocol is version 2 (`metadata-protocol.md`).

| Key | Default | Effect |
|---|---|---|
| `transcode.encoder` | `none` | `none`: no transcoding (capacity 0): a non-empty hook list is `rejected`, HEVC/AV1 sources (which need the H.264 compatibility rendition) close with `limit_exceeded`, Opus/FLAC/AC-3 audio closes with `protocol_error`. `gpu`: NVENC; the start fails (exit 1) when the NVENC probe fails. `cpu`: libx264, for development and testing |
| `transcode.ffmpegPath` | `ffmpeg` | Program to run (a wrapper script must `exec` FFmpeg, so the engine signals and the parent-death kill reach FFmpeg). External FFmpeg 6.1 or later with `h264_nvenc` (gpu) or `libx264` (cpu). Checked at start: for `gpu` an NVENC encode through `hwupload_cuda,scale_cuda` (up to 60 s; it compiles and caches the CUDA filter, about 7 s on a cold cache), `ffmpeg -version` for `cpu` |
| `transcode.maxEncoders` | 0 | Capacity in encoders: one per transcoded or compatibility video rendition and one for audio transcoding. Admission reserves the hook's rendition count (else `rejected`, detail `transcode_capacity`) and adjusts it when the codecs are known (else `limit_exceeded`, detail `transcode_capacity`). GeForce: at most 8 (NVENC session limit). CPU: from the most expensive expected source (`docs/20261205-1142_rust-port_M3-transcode_report.md`) |
| `transcode.compatBitrateKbps`, `audioBitrateKbps` | 6000, 128 | H.264 compatibility rendition (for HEVC/AV1 sources) and AAC bitrates |
| `transcode.stallTimeoutMs`, `maxInputBufferMs`, `restartMaxDelayMs`, `gpuProbeIntervalMs` | 3000, 2000, 30000, 30000 | Transcoder failure detection, restart backoff cap and GPU re-probe interval |

The hook response may carry `transcode: [{ height, bitrate, maxFrameRate }]` (`node:examples/hook-server/allow.example.json`). Renditions at or above the source height are dropped; multitrack input ignores the list. A transcoder failure keeps the ingest and the source rendition; the affected renditions (all of them when audio is transcoded) show `EXT-X-GAP` until FFmpeg restarts at a later segment (backoff from 1 s, doubling to `restartMaxDelayMs`). Changes to `transcode.*` need a restart.

Deployment:
- FFmpeg is not shipped with the engine; install it on the host or in the image (the Ubuntu build is GPL and runs as a separate program).
- FFmpeg children (sessions and probes) are killed by the kernel when the engine process dies, also on SIGKILL or a crash (`PR_SET_PDEATHSIG`), so no orphan encoder keeps running.
- (P11) CUDA compute cache: FFmpeg's CUDA filter is compiled for the GPU at first use (about 7 s), longer than `maxInputBufferMs`; the start check compiles it and writes it to the cache, and the sessions load it from there. The cache directory (`CUDA_CACHE_PATH`, else `$HOME/.nv/ComputeCache`) must be writable by the engine user, and `CUDA_CACHE_DISABLE` must not be set; otherwise every GPU session fails with `input_backlog`. Check this for service accounts without a writable home (for example systemd `DynamicUser` or `ProtectHome`).
- FFmpeg children inherit the engine's environment, CPU set and cgroup, so on a small node they share the engine's cores. Measured on 2 dedicated cores with 3 CPU-transcoded 1080p streams (about 1.26 cores used): running FFmpeg at `nice` 10 through a wrapper did not change the source part lag (p99 about 2.5 ms either way) and raised the transcoded part latency slightly, so it is not recommended (`docs/20261208-1800_capacity-sizing_report.md` §9).
- GPU: NVIDIA driver with NVENC/NVDEC. `transcode.maxEncoders` is per process and the engine uses the first visible GPU: run one engine process per GPU (`CUDA_VISIBLE_DEVICES`), and on GeForce keep the sum of `maxEncoders` of a host within its session limit. The GPU path decodes on the GPU (`-hwaccel cuda`) with no software fallback, and the start probe does not test decoding: the GPU must decode every accepted source codec (T4 decodes H.264 and HEVC but not AV1; L4 decodes all three). Containers need the NVIDIA Container Toolkit with `NVIDIA_DRIVER_CAPABILITIES` including `video` (for example `compute,utility,video`) and, on Kubernetes, the NVIDIA device plugin.
- Cloud NVENC instances: AWS g4dn (T4), g6 (L4); GCP G2 (L4); Azure NCasT4_v3 (T4). Data-center GPUs have no session limit; set `maxEncoders` from a load-tool run (`ENGINE_BIN=<engine binary> npm run loadtest -- --mode transcode` in the Node repository, `node:tools/loadtest/README.md`). Managed services (MediaLive, IVS, GCP Live Stream API) replace the whole pipeline and do not list LL-HLS output.
- HEVC: ingesting and decoding HEVC may need a patent license (Access Advance) in some deployments; this is a business decision (`node:docs/media-engine-core_requirements.md` §11.4). Output renditions are H.264 only.

## 12. Recording (P10)

A publish whose admission hook response has `"record": true` is recorded: the engine uploads every init and complete segment of every rendition to object storage, plus index objects (`docs/metadata-protocol.md` §10). It never deletes objects. With `recording.storage` absent, such a publish is rejected (`closed` reason `rejected`, detail `record_unsupported`).

| Key | Default | Effect |
|---|---|---|
| `recording.storage` | absent (disabled) | `{ "type": "s3", "endpoint", "region", "bucket", "accessKeyId", "secretAccessKey", "pathStyle": false, "prefix": "" }`, or `{ "type": "dir", "path", "prefix": "" }` for development and tests only. Object keys are `<prefix>live/<connectionId>/[r<id>/]…`; a non-empty prefix gets a trailing `/` |
| `recording.maxBufferBytes` | 1073741824 | Bytes of segments waiting for upload. Over it, new segments are dropped (reported). The segments are shared with the HLS output, so they use extra memory only once the HLS window has evicted them. Init segments and index objects are counted but always accepted, so they can take the buffer above the limit. Size it as the node's recorded bitrate × the storage outage to survive (100 streams × 6 Mbit/s ≈ 75 MB/s → about 14 s at the default), inside the node's memory budget (§6) |
| `recording.maxConcurrentUploads` | 64 | Requests in flight per node |
| `recording.retryTimeoutMs`, `recording.requestTimeoutMs` | 60000, 15000 | A failed upload is retried (1 s doubling to 10 s) until `retryTimeoutMs`, then dropped; each request is aborted after `requestTimeoutMs`. So `retryTimeoutMs`, not the buffer, bounds the storage outage a recording survives; time spent queued behind `maxConcurrentUploads` is not counted in it |
| `recording.indexIntervalMs` | 60000 | Interval of index objects while a connection is recorded. Index entries accumulate while index writes fail. A recording whose final index is missing lacks the entries settled since the last index that reached storage: with working storage at most this interval plus the index write time; while index writes keep failing, everything since the last stored index. A longer interval enlarges that loss; a shorter one multiplies the index objects a reader fetches |
| `shutdown.recordingFlushTimeoutMs` | 10000 | At exit, time for pending uploads and final indexes before the metadata flush; add it to the orchestrator termination grace period. Segments not uploaded by then are reported dropped and their recording stays incomplete |

Changes to `recording.*` need a restart (SIGHUP does not reload them).

Storage:
- AWS S3: `endpoint` `https://s3.<region>.amazonaws.com`, the bucket's `region`; `pathStyle: false`.
- Google Cloud Storage: `endpoint` `https://storage.googleapis.com`, `region` `auto`, and an HMAC key of a service account with object create permission on the bucket (`accessKeyId` = HMAC access ID, `secretAccessKey` = HMAC secret). Manual check after setup: publish one recorded stream, stop it, and confirm the bucket has `init-*.mp4`, `seg-*.m4s` and an `index-*.json` with `"complete": true` under `<prefix>live/<connectionId>/`.
- Other S3-compatible services: usually `pathStyle: true`.
- The bucket's lifecycle rules (or another system) delete objects; the engine does not. Viewers read objects through the CDN from the bucket, not from the engine.
- A crash loses the segments not yet uploaded, and the recording has no complete index.
- Losses: a dropped segment shows as a `recording_segment` message with `status` `dropped` and in `engine_recording_segments_dropped_total`; a dropped final index shows only as the `warn` log line `recording: index dropped` with `"final": true` (with `false` the entries move to the next index). Alert on that log line or check on the reader side for a recording without an index with `"complete": true` after its connection closed (no repair path; the missing entries cannot be rebuilt from the objects).
- Capacity: recording adds upload bandwidth (the sum of rendition bitrates per recorded stream) and engine CPU: about 0.0008 core and 0.3 MB of RSS per recorded MB/s, measured with plain HTTP to a local S3-compatible store (`docs/20261208-1800_capacity-sizing_report.md` §9); HTTPS to the store adds TLS CPU on the engine thread. The other capacity figures (`docs/20261204-2100_rust-port_M1-comparison_report.md`, `docs/20261205-1142_rust-port_M3-transcode_report.md`) were measured without recording.

## 13. Container

The repository's `Dockerfile` builds one image for `transcode.encoder` `none`, `cpu` and `gpu`: the engine compiled with Rust 1.98.1 on Debian 13 (`rust:1.98.1-trixie`), run on `debian:trixie-slim` with Debian's FFmpeg 7.1. The image has no Node.js; `/app` holds only the binary `/app/neolab-media-engine`. The process runs as `engine` (uid 1000) and reads its config from `/etc/neolab-media-engine/config.json`; the image holds no config. Logs are JSON lines on stdout.

Build from a release tag (private services pin the tag, Node requirements R15.5):

```bash
git checkout v0.2.0
docker build -t neolab-media-engine:v0.2.0 .
# optional: pin the base images
docker build --build-arg RUST_IMAGE=rust:1.98.1-trixie@sha256:<digest> \
  --build-arg RUNTIME_IMAGE=debian:trixie-slim@sha256:<digest> -t neolab-media-engine:v0.2.0 .
```

Run (`none` or `cpu`), then add `--gpus all` for `gpu` (NVIDIA Container Toolkit; the image sets `NVIDIA_DRIVER_CAPABILITIES=compute,utility,video`; on Kubernetes the NVIDIA device plugin):

```bash
docker run -d --name engine --network host --stop-timeout <seconds> \
  -v /etc/neolab-media-engine:/etc/neolab-media-engine:ro \
  neolab-media-engine:v0.2.0
```

- Ports: inside the container use ports ≥ 1024 (a non-root process cannot bind lower ports where `net.ipv4.ip_unprivileged_port_start` is not lowered, as on Kubernetes); expose 443 for RTMPS through the L4 LB or a port mapping. With port mappings (`-p`) instead of the host network, listeners must bind `0.0.0.0` and `advertise.*` must name the addresses reachable from outside.
- Mounts: config and TLS files must be readable by the container user. For `SIGHUP` rotation (§2, §10) mount the directory, not a single file or a Kubernetes `subPath`: those pin the original file, so a replaced file is never seen. A `dir` recording store must be writable by the container user.
- CUDA compute cache (`gpu`): the image sets `CUDA_CACHE_PATH=/var/cache/cuda` (mode 1777, any uid). With a read-only root filesystem mount a writable volume there (for example an `emptyDir`); a persistent volume only shortens the start check (§11).
- Signals: the engine is PID 1 and handles `SIGTERM`, `SIGINT` and `SIGHUP` itself. `docker stop` or pod termination sends `SIGTERM` (signal drain, §3); set `--stop-timeout` or `terminationGracePeriodSeconds` to the §3 grace period (the Docker default is 10 s). The engine raises its soft open-file limit to the hard one (§6); set the hard limit with `--ulimit nofile=<n>:<n>` or the pod's runtime defaults. `docker kill -s HUP engine` reloads (§2).
- Hardening: limit memory (`--memory`, from §6 plus FFmpeg), processes (`--pids-limit`; threads count, so allow the engine about 520, since tokio's blocking pool for DNS and the `dir` store may grow to 512 threads, plus the threads of the FFmpeg sessions) and, on shared hosts, CPUs (`--cpuset-cpus`, §6). The engine can run with a read-only root filesystem (`--read-only`; mount writable volumes only for `CUDA_CACHE_PATH` and a `dir` store) and with all capabilities dropped (`--cap-drop ALL`, ports ≥ 1024). Probes: liveness `GET /health/live` and readiness `GET /health/ready` on the control port (§3). Bind `control.host` and `metrics.host` to a private address (they default to all addresses), and set a finite `shutdown.maxDrainWaitMs` in the deployment config, for example `"shutdown": { "maxDrainWaitMs": 600000 }` with a matching grace period (§3): connections may last `rtmp.maxConnectionDurationMs` (48 h by default).
- Licensing: this repository does not publish images. The image contains Debian's FFmpeg (GPL); running a self-built image in your own service does not distribute it, but whoever distributes a built image (a public registry, customers) must meet the GPL terms for FFmpeg, such as offering its source (Debian source packages).
- Verification: in the Node repository, `ENGINE_BIN=<engine binary> ENGINE_IMAGE=<image> npx vitest run --config vitest.e2e.config.ts --reporter=verbose test/e2e/container.test.ts` runs `node:test/e2e/container.test.ts`, the container tests (playback, CPU and GPU transcoding, signals, image contents); without `ENGINE_IMAGE` they are skipped. This file does not start `ENGINE_BIN`; a non-empty value only selects the check that `/app` holds this engine's binary (without it the test expects the Node image layout and fails). CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, `cargo clippy`, `cargo test`, the Node black-box process tests against the release binary, the image build and a check that the image has no Node.js on every push and pull request to `main`; `.github/workflows/e2e.yml` runs the Node end-to-end tests with the binary and the image, and the S3 recording test, when started manually. Both check out the Node repository at the commit above. GPU cases are skipped on machines without NVENC.
