# engine-review — Open review of the Rust engine (performance, resources, timing, consistency, formal verification)

Status: REVIEW RECORD, no decision taken. The user decides later which items become requirements. No code was changed by this review.
Reviewed commit: `e9e6667` (after M5). Line numbers refer to that commit. `node:` paths refer to the Node engine repository (reference tag `v0.1.0`).
Parity rule: the port must keep Node `v0.1.0` behavior (`docs/20261204-1158_rust-port_requirements.md` C3, §4). Each item says whether a change keeps parity ("parity kept"), restores it ("restores parity") or deviates ("deviation, needs approval").

## 1. Method

- Four read-only reviews (subagent `review-agent-fable`), one topic each: memory and disk offload; blocking, leaks and lifecycle races; infrastructure and hardware; contradictions and formal-verification candidates.
- The main agent re-checked every high-severity claim against the code (and Node where parity was claimed) before recording it. Column "Check" below: **V** = verified by the main agent (code read or experiment), **R** = verified by the reviewer by reading code, **I** = inferred, **A** = depends on an assumption not verifiable in the repository.
- Not done: no load test, soak test, fuzzing or FFmpeg/Docker run.

## 2. Premises corrected by the review

| # | Premise | Finding |
|---|---|---|
| P-1 | Moving data from RAM to disk saves much memory | Partly. The recording buffer holds the HLS store's own `Bytes` (`src/recording/recorder.rs:673,779`), so in steady state it adds about 0 RAM; spooling it to disk only helps during a storage outage. Moving old HLS segments to files could save about 90 % of per-stream RAM, but page cache is charged to the cgroup, every media byte is written to disk once (about 77 MB/s per 100 streams at 6.17 Mbit/s), and `get_segment` / `get_part` are synchronous on the single engine thread (`src/http/server.rs:351,363`, `src/hls/waiters.rs:64`), so it is an architecture change |
| P-2 | Memory per stream is a fixed property of the engine | It follows from configuration: TARGETDURATION is `hls.maxSegmentDurationSec` (default 12) regardless of the real segment length (`src/hls/store.rs:326-328`); the window keeps ≥ 3 × 12 s (`store.rs:646`) and evicted segments stay another 3 × 12 s (`store.rs:672-676`): 72–76 s ≈ 57 MB at 6.17 Mbit/s, matching the measured ~60 MB (`docs/20261204-2100_rust-port_M1-comparison_report.md` §3). Same in Node (`node:src/hls/store.ts:198-199,381,402`) |
| P-3 | CPU is the capacity limit | After the port halved CPU per stream, RAM and NIC bind first on a typical host (§5 I-1) |
| P-4 | Node writes stdout synchronously to a pipe, so the Rust synchronous log write is parity (design N3) | False on this host: Node v22.23.4 writing 300 KiB to a pipe whose reader slept returned in 5 ms with `process.stdout.writableLength` = 241664 (buffered, non-blocking). See B-1 |

## 3. Blocking, leaks and timing (bug class)

| # | Finding | Evidence | Impact | Severity | Check | Parity |
|---|---|---|---|---|---|---|
| B-1 | Log lines are written to stdout with a blocking `write_all` + `flush` on the engine thread. If the log reader stalls (container log driver, full disk), the pipe fills and the whole process stops: RTMP reads, HTTP, timers, FFmpeg feeding, and the SIGTERM handler (same thread); only SIGKILL works. At `debug`, each FFmpeg stderr line is such a write (`src/transcode/session.rs:1136-1166`) | `src/log.rs:45-50`; `src/engine.rs:303-311`; Node `node:src/log/index.ts:17` (`process.stdout.write`) | All streams of the process freeze | High | V (experiment P-4) | Restores parity |
| B-2 | `Rc` cycle leaks every FFmpeg session: `Run.session` (`src/transcode/transcoder.rs:278`, set at `:981`, never cleared) → `FfmpegSession(Rc<Inner>)` → `Inner.h: Rc<dyn SessionHandlers>` (`src/transcode/session.rs:511`, not replaceable) → `Handlers.run: Rc<Run>` (`transcoder.rs:360-363`). `Drop for Inner` (`session.rs:1298-1310`) never runs. Retained: MKV writer, FLV readers, args, stderr tail, and through `Run.outputs[].slot` the follower rendition pipelines. Timers, fds and the child are released | as listed; `tests/leaks.rs` does not cover transcoding | Memory grows with every session, including every restart of a failing transcoder | Medium (High for crash-looping transcodes) | V (reference chain) | Rust only (Node GC collects the cycle) |
| B-3 | A panic (or `js_throw`, which uses `resume_unwind`, `src/transcode/mod.rs:17-22`) inside a timer / immediate / microtask callback unwinds into the evloop driver task; tokio catches it, the driver is dropped and `DriverGuard::drop` replaces the scheduler state (`src/evloop.rs:124-132`): every pending timer of the process is discarded (timeouts, heartbeats, retention removal, drain wait) and timer ids restart, so stale `TimerId`s alias new timers. The process keeps running. Same exposure: FFmpeg output socket task (`src/netsock.rs:530-548`), signal task (`src/engine.rs:305-309`), recorder upload continuation (`src/recording/recorder.rs:811-819`). No `panic = "abort"`, no panic hook (`Cargo.toml`) | as listed; comment `transcoder.rs:16-17` says "uncaught error as in Node" | Silent degradation; closed streams never removed (memory leak), timeouts stop | Medium–High (likelihood unknown) | V (mechanism) | Node crashes and restarts with a new `bootId` (R9.5): deviation today, a fix restores parity |
| B-4 | The soft `RLIMIT_NOFILE` is not raised (no `setrlimit` in `src/`). On `EMFILE` each accept loop logs one synchronous error line and sleeps 10 ms (`src/rtmp/server.rs:621-626`, `src/http/listener.rs:86-92`, `src/http/server.rs:657-662`). Need: up to 1000 RTMP (`rtmp.maxConnections`) + Shield connections + hook + 64 uploads + FFmpeg socketpairs | as listed; Node raises the soft limit at start (reviewer checked `/proc/<pid>/limits`: 1024 → hard limit) | Connections fail under a 1024 soft limit; log flood | Medium | V (Rust), R (Node) | Restores parity |
| B-5 | Listen backlog is 128 (tokio → mio 1.2.5 `net/tcp/listener.rs`, same as Rust std), Node uses 511 | mio source; binds at `src/rtmp/server.rs:732,743`, `src/http/server.rs:713`, `src/http/listener.rs:70` | A reconnect burst > 128 in one loop turn drops SYNs (about 1 s client retry) | Low | V | Small deviation; a fix restores parity |
| B-6 | Held-request registry is O(W·H) per part event (filter, then `any` + `position` + `Vec::remove` per waiter); Node uses a `Set` | `src/hls/waiters.rs:150-162,176-213`; `node:src/hls/waiters.ts:92-101` | Engine-thread time with many direct viewers (estimate 1–3 ms per part at H = 10 000); low behind the Shield | Medium (direct) / Low | V | Performance only, parity kept |
| B-7 | No write timeout on HTTP responses and no TCP keepalive; a client that stops reading keeps its connection, fd and the segment `Bytes` (past eviction) | `src/http/h1.rs:1430-1447,1669-1676,1790-1801`; no `SO_KEEPALIVE` in `src/` | Pinned memory per stalled client (1.5–30 MB) | Medium if exposed directly, Low behind the Shield | R (Rust), I (Node) | Likely same as Node |
| B-8 | Durations measured with the wall clock (`src/log.rs:53` `system_clock`): retired-segment grace (`store.rs:664,674`), recorder retry limit (`recorder.rs:765,869-879`), transcoder restart `not_before` (`transcoder.rs:624,1242`), session stall check (`session.rs:1080`), metadata no-progress watchdog (`hub.rs:573,597`), `durationMs`. evloop / HTTP timers are monotonic | as listed | A clock step (NTP, VM resume) shortens or stretches these | Medium–Low | V (transcoder, session) / R | Same as Node (`Date.now`) |
| B-9 | At exit, FFmpeg's SIGKILL-after-2 s is an evloop timer that `exit(0)` (`src/engine.rs:213`) does not wait for; no `PDEATHSIG` / `kill_on_drop` | `src/transcode/session.rs:960-977` | An FFmpeg ignoring SIGTERM can be orphaned outside a container | Low | I | Same as Node |
| B-10 | Awaits without a kill arm or timeout: `reject()` write and `io.shutdown()` (`src/http/h1.rs:1464,1893-1899`); `http.close()` joined without timeout (`src/engine.rs:239`); `rtmp.close()` waits for raw sockets to empty (`src/rtmp/server.rs:755-781`) | as listed | Possible exit hang with a peer that stops reading at exactly a full send buffer | Low | I (speculative) | — |
| B-11 | SHA-256 of every recording body on the engine thread, repeated for every attempt | `src/recording/storage/s3.rs:282-288,434`; `node:src/recording/storage/s3.ts:88` | Hash work = recorded bitrate/8 per second (about 4–7 % of the core at 100 MB/s with SHA-NI; more without) | Low–Medium | R | Same as Node; `UNSIGNED-PAYLOAD` would change the S3 request (deviation) |
| B-12 | Other synchronous bursts: subscribe snapshot of all streams in one callback (`src/metadata/hub.rs:378-404`), playlist rendered per request without cache (`src/http/server.rs:210-211`), TLS handshakes on the engine thread, FFmpeg `fork` on the engine thread (`session.rs:249-259`) | as listed | ms-level stalls at large counts | Low | I | Same as Node |

Checked and found correct (reviewer, code reading): RTMP connection timers (`src/rtmp/connection.rs:335-343,1142-1150`); FFmpeg fds CLOEXEC, child ends closed in the parent, child always reaped (`session.rs:214-261,919-923`); probe timeout and reap (`src/transcode/probe.rs:238-285`); header / request timeouts against slowloris (`h1.rs:73-78,1301-1318`); held requests cancelled on client close (`h1.rs:1628-1642`); recorder bounds, request timeout, retry limit, close deadline (`recorder.rs:655,781-797,870-881,1296-1325`); metadata subscriber cleanup and watchdog (`hub.rs:233-234,591-614,730-747`); events buffer and flush deadline (`src/events.rs:234-236,311-315,456-463`); shutdown order equals Node (`src/engine.rs:223-248`, `node:src/main.ts:139-159`).

## 4. Memory

| # | Finding | Evidence | Numbers | Check | Parity |
|---|---|---|---|---|---|
| M-1 | HLS store: no byte cap; about 95 % of RSS; 72–76 s of media per rendition (P-2). `rtmp.maxStreams` absent = unlimited (`src/config.rs:929-933`) | `store.rs:326,646,672-676` | 57 MB per 6.17 Mbit/s rendition; about 190 MB at the 20 Mbit/s ingest cap; up to 240 MB with 12 s GOPs; each transcoded rendition adds its own | V | — |
| M-2 | Lowering `hls.maxSegmentDurationSec` is the cheapest reduction: config only, same output as Node for the same config. Limits: ≥ `segmentTargetMs/1000` (`config.rs:1019`), `timestampJumpMs` < max × 1000 (`config.rs:1057`), hold timeout default 3 × max (`src/http/server.rs:527-530`), a GOP longer than the max closes the connection | as listed | 4 → about 20 MB (−65 %); 6 → about 29 MB (−49 %). Players: TARGETDURATION and non-LL start point (36 s → 12 s behind live) change | V | Parity kept |
| M-3 | A closed stream keeps its whole state for `hls.retentionMs` (60 s); not counted by `maxStreams` | `store.rs:1272-1284`; `node:src/hls/store.ts:749` | about 57 MB per closed stream for 60 s; reconnect storms accumulate | R | Same as Node |
| M-4 | RTMP reassembly: 2 × `maxMessageBytes` = 16 MiB per connection (checked before copying, `src/rtmp/chunk.rs:258,273,324`; 64 chunk streams `:210`) | as listed | 1000 hostile connections → 16 GiB; reachability before publish authorization not traced | R | Same as Node |
| M-5 | Recording buffer: shared `Bytes` (no extra RAM in steady state); during an outage up to `maxBufferBytes` (1 GiB per process). Inits and index bodies bypass the cap (`recorder.rs:575,1203`); pending index entries grow during a long outage (`recorder.rs:1222-1229`) | as listed | Spooling to disk would only extend outage survival | R | Spooling = new key, deviation |
| M-6 | Old HLS segments to files (disk offload) | P-1 | Keep open segment + 2 complete in RAM: saves about 52 of 57 MB per stream; costs disk write = bitrate × streams, async I/O off the engine thread, new error cases (disk full) | I | Deviation (design P1 one-to-one rule, new config) |
| M-7 | Smaller items: transcoder stdin copies bounded by `maxInputBufferMs` (about 1.5 MB per stream, `session.rs:942-950,1054-1068`); FLV output reader re-copies an incomplete tag per push (`src/transcode/flvreader.rs:124-131`); metadata snapshot per new subscriber about streams × 8 KB; events buffer about 5 MB | as listed | small | R / I | — |
| M-8 | Allocator: system malloc, no global allocator (design N2). Fragmentation under stream churn is unmeasured | `Cargo.toml` | — | I (speculative) | — |

## 5. Infrastructure and hardware

Assumptions for I-1: host 8 physical cores, 64 GB, 10 Gbit/s NIC at 70 % budget; streams 6.17 Mbit/s single rendition; S = Shield nodes pulling each stream.

| # | Finding | Evidence | Recommendation | Severity | Change type | Check |
|---|---|---|---|---|---|---|
| I-1 | Bottleneck order: CPU about 1120–1670 streams (7–8 processes × 160–209); RAM about 1000 (857 with recording buffers counted in full); NIC send 1134 (S = 1, no recording), 567 (S = 2 or recording), 378 (S = 2 + recording) | M1 report §2–§4; `docs/architecture-overview.md` §4 | Document a three-resource sizing model in `docs/operations.md` §6; set `rtmp.maxStreams` from the minimum | High | Doc / operator | A |
| I-2 | No memory-based admission; no documented memory limit rule or RSS alert | `src/rtmp/server.rs:236-241`; `docs/operations.md` §6, §8 | Rule: limit ≥ 0.2 GB + maxStreams × (rendition bitrates/8) × (6 × maxSegmentDurationSec + 6 s) × 1.2 + FFmpeg; alert on `engine_memory_bytes{type="rss"}` | High | Doc (code optional) | R |
| I-3 | Multi-process layout not documented: per-process ports, `nodeId`, `advertise.*`; pin with cpuset (a CPU quota throttles the single engine thread); keep NIC IRQs off pinned cores | grep of docs; M1 report §1 | Add a layout section | Medium | Doc / operator | R |
| I-4 | FFmpeg has no thread control (`-threads`, `-filter_threads`, x264 `threads`) | `src/transcode/command.rs:174-194,262-309` | Config keys for threads, or a wrapper as `ffmpegPath`; re-run the M3 load test | Medium (High on ≥ 32-thread hosts) | Code (or operator wrapper) | V (grep) / A (thread counts) |
| I-5 | FFmpeg children inherit the engine's CPU set, cgroup and environment | `session.rs:237-256`; `transcoder.rs:929` | Separate transcoding pools; wrapper with `taskset` / `nice` | High for CPU transcoding nodes | Operator (code optional) | R |
| I-6 | `transcode.maxEncoders` is per process; the GeForce NVENC session limit is per host; no GPU device selection | `src/transcode/capacity.rs:12-16`; `command.rs:186-190` | Document: sum of `maxEncoders` per host ≤ limit; one process per GPU with `CUDA_VISIBLE_DEVICES` | High | Doc / config | R / A |
| I-7 | GPU path always uses `-hwaccel cuda` (no software decode fallback); the start probe tests upload/scale/encode only, not decode. T4 has no AV1 decode (A) while operations lists T4 and accepts AV1 | `command.rs:186-190,248-252`; `probe.rs:79-98`; `docs/operations.md` §11 | Per-GPU decode matrix in docs; probe decode per accepted codec | Medium–High | Doc / code | R / A |
| I-8 | Recording CPU (SHA-256, TLS) and GPU-node CPU/memory were never measured | `docs/operations.md` §12; M3 report §4 | One capacity run with recording; GPU sizing run on the target instance | Medium | Measurement | R |
| I-9 | Readiness covers drain and `maxStreams` only (Node R4.8 by design); a transcoding node with no encoder left stays ready | `src/control/server.rs:348-363` | On transcoding pools set `maxStreams` = `maxEncoders` / encoders per stream; document | Medium | Config / doc | R |
| I-10 | HTTP keep-alive fixed at 5 s, no config | `src/http/h1.rs:73` | Shield upstream idle timeout < 5 s, retry idempotent GETs | Low | Operator / doc | R |
| I-11 | Container: no probe example; run example lacks `--ulimit nofile`, `--memory`, `--cpuset-cpus`, pids limit; `config.example.json` has no `shutdown.maxDrainWaitMs` while `maxConnectionDurationMs` is 48 h; read-only rootfs / cap-drop not documented; full Debian FFmpeg also in `none` images; host networking is fine but bind control/metrics to a private address | `Dockerfile`; `docs/operations.md` §3, §13; `config.example.json:10,37,59-64` | Doc and example updates; optional slim image | Medium–Low | Doc / Dockerfile | R |

## 6. Contradictions and unconsidered behaviors

| # | Finding | Evidence | Severity | Check |
|---|---|---|---|---|
| C-1 | "1 process = 1 thread" vs tokio blocking pool for DNS (hyper `HttpConnector`) and the `dir` store (`tokio::fs`) | `docs/architecture-overview.md` §1, §5; design N3; `src/admission/hook.rs:113-126`; `src/recording/storage/s3.rs:337-350`; `src/recording/storage/dir.rs:123-164` | Low | R |
| C-2 | Design N3 states the synchronous stdout is "as in Node"; it is not (B-1, P-4) | design N3 | High (via B-1) | V |
| C-3 | Signal-drain exit drops the HLS store about 1 s after the last connection closes, not after `hls.retentionMs` (R5.8); undocumented in `docs/operations.md` §3 | `src/engine.rs:183-249`; same in `node:src/main.ts:139-159` | Low–Medium | V |
| C-4 | `recording.maxBufferBytes` text ("memory for data waiting for upload", size = bitrate × outage) vs accounting of shared bytes; `retryTimeoutMs` (60 s) caps outage survival regardless of buffer size; time queued behind `maxConcurrentUploads` is not counted against `retryTimeoutMs`; index entries grow during an outage | `docs/operations.md` §12; `recorder.rs:655,711,776,870-879,1069,1196-1204` | Medium | R |
| C-5 | Readiness ignores transcode capacity (by design, Node R4.8) but `docs/operations.md` §3 does not say so | I-9 | Medium | R |
| C-6 | GPU or FFmpeg loss after start is detected only after a session fails; `gpuProbeIntervalMs` is only the retry interval while unusable; also applies to `cpu`, while operations §8 says "limit 0 means the GPU probe fails"; no lifecycle event | `src/transcode/transcoder.rs:1265`; `src/transcode/probe.rs:386-390,419,497-503` | Medium–Low | R |
| C-7 | Metric `engine_admissions_total{result="capacity"}` counts both `hook_busy` and `max_streams`; operations §8 reads it as "scale out" | `src/rtmp/connection.rs:75,822-826`; `docs/operations.md` §8 | Medium–Low | R |
| C-8 | Slow hook at `hook.maxConcurrent`: excess publishes rejected at once, each emits a `closed` event to the same backend; readiness stays 200; encoder retries can sustain the storm and may overflow the events buffer (oldest dropped) | `connection.rs:825-838`; `docs/operations.md` §4, §6 | Medium | I |
| C-9 | Timer values above 2147483647 ms become 1 ms (Node semantics); unbounded keys `rtmp.idleTimeoutMs`, `startupTimeoutMs`, `noMediaTimeoutMs`, `hls.holdTimeoutMs`, `hls.retentionMs`; operations §7 advises raising `noMediaTimeoutMs`. `hook.timeoutMs` goes through `tokio::time::timeout` without the clamp (possible divergence, untested) | `src/evloop.rs:150-157`; `src/config.rs:915-917,975,1024,1034`; `hook.rs:272` | Low–Medium | R / I |
| C-10 | A dropped final recording index (outage > `retryTimeoutMs`) leaves the recording incomplete with only a log line; no repair path documented. `dir` store: temp files left on exit, no fsync | `recorder.rs:1215-1218`; `docs/metadata-protocol.md` §10; `dir.rs:128-131,160-179` | Low–Medium | R |

Consistent (no finding): grace-period formula vs shutdown sequence (`docs/operations.md` §3, `src/engine.rs:223-249`); `hls.retentionMs` vs retired grace (independent, lazy purge); metadata subscriptions and held requests during drain.

## 7. Formal and semi-formal verification candidates

There is no proptest, fuzz or Kani setup today. Loom does not fit (no shared-memory concurrency: no `Mutex`, atomics or spawned threads in `src/`).

| Rank | Component | Property | Method | Existing coverage | Effort | Value |
|---|---|---|---|---|---|---|
| 1 | RTMP chunk parser `src/rtmp/chunk.rs` | No panic for any bytes and split; buffered ≤ 2 × `maxMessageBytes`; output independent of split | cargo-fuzz + proptest; Kani on `step` | `tests/chunk.rs`, `rtmp_protocol.rs`, `rtmp_limits.rs` | Small | High |
| 2 | HTTP/1.1 parser `src/http/h1.rs` | No panic; split-invariant; never accepts both `Content-Length` and `Transfer-Encoding`; header limits | cargo-fuzz, differential against `httparse` | `http_h1.rs`, `http_node.rs`, `http_flood.rs` | Small–Medium | High |
| 3 | AMF0, FLV/E-RTMP, PROXY v1/v2, handshake, bit readers, SPS parsers | No panic; AMF0 depth bound; `decode(encode(v)) == v`; PROXY split-invariant | cargo-fuzz per parser; Kani for index arithmetic | `amf0.rs`, `proxy.rs`, `ertmp_parse.rs`, `flv_m1.rs`, `codec_config.rs` | Small each | High |
| 4 | Timeline `src/media/timeline.rs` | Output ≥ 0 and non-decreasing (video strictly); invariant under a constant mod 2³² offset; no i64 overflow | Kani + proptest | `tests/timeline.rs`, `media_timeline_pipeline.rs` | Small | High |
| 5 | Metadata hub `src/metadata/hub.rs` | Applying the emitted messages by `docs/metadata-protocol.md` §5 reproduces the store snapshot; `closed` never lost; queues bounded | Model-based proptest (random store ops × backpressure); optional TLA+/Quint | `metadata_hub.rs`, `metadata_slow.rs`, `metadata_v2.rs` | Medium | High |
| 6 | Recorder `src/recording/recorder.rs` | Byte counter = sum of items; in-flight ≤ limit; every segment in exactly one index; final index only when settled | TLA+/PlusCal + model-based proptest with a fake store | `recorder.rs`, `recording_storage.rs`, `leaks.rs` | Medium | High |
| 7 | Part cutter `src/media/cutter.rs:295-380` | Every part ≤ PART-TARGET; non-final, non-independent parts ≥ 85 %; hint = next part | proptest | `cutter.rs`, `media_timing.rs` | Small | Medium–High |
| 8 | Connection lifecycle and drain | Exactly one `closed` per connection; leases released once; drain reaches `closing` once; nothing registered while draining | TLA+/PlusCal | `rtmp_lifecycle.rs`, `rtmp_close.rs`, `admission.rs` | Medium | Medium |
| 9 | `src/transcode/capacity.rs` | `used` = held units of open leases; no underflow; `release` idempotent | Kani / proptest | `transcode_capacity.rs` | Small | Medium |
| 10 | evloop `src/evloop.rs` | (deadline, creation) order; microtasks before next macrotask; a panicking callback does not drop other timers (false today, B-3) | proptest against a reference model | `evloop.rs`, `handshake_timers.rs` | Small–Medium | Medium |
| 11 | HLS store window | Kept complete duration ≥ 3 × TD; media sequence monotonic; discontinuity sequence = evicted discontinuities; referenced inits kept | proptest | `hls_node.rs`, `store_observer.rs` | Small–Medium | Medium |
| 12 | Transcoder restart and gap marking | At most one session; every source msn appears in every transcoded rendition as media or gap; backoff rule | TLA+ + scenario proptest | `transcode_transcoder.rs`, `transcode_session.rs` | Large | Medium |

Complement: leak tests with `Weak` counts per session / connection (would catch B-2).

## 8. Open decisions (for the user)

| # | Question | Options |
|---|---|---|
| D-1 | Fix the bug-class items B-1 (log write), B-2 (Rc cycle), B-3 (panic handling), B-4 (fd limit), optionally B-5 / B-6 | Each restores parity or is Rust-only; goes through the requirements → design → implementation flow |
| D-2 | Memory | (a) lower `hls.maxSegmentDurationSec` (needs a guaranteed encoder GOP), (b) document sizing + RSS alert, (c) evaluate disk offload (deviation) |
| D-3 | Documentation-only items | §5 I-1..I-3, I-6, I-7, I-9..I-11 and §6 C-1, C-3..C-7, C-9, C-10 |
| D-4 | Code items beyond bugs | I-4 thread control, I-7 decode probe, B-7 write timeout, B-11 unsigned payload (deviation) |
| D-5 | Verification | Start with fuzzing ranks 1–3, then proptest / Kani ranks 4 and 7, then model-based / TLA+ ranks 5, 6, 8 |
| D-6 | Measurements | Capacity with recording on (I-8), GPU node sizing (I-8), RSS soak under stream churn (M-8) |
