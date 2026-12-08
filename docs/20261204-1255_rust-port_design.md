# rust-port — Design

Status: CONFIRMED by the user on 2026-12-04 (round 2, including N1–N6). Requirements: `docs/20261204-1158_rust-port_requirements.md` (CONFIRMED). Traceability (requirements §8): `docs/20261204-1255_rust-port_traceability.md`. M1 tasks: `docs/20261204-1255_rust-port_M1-tasks.md`.
Round 2 applies the read-only review of round 1 (review-agent-fable, findings F-01–F-18, all accepted after checking; F-10 decided by the user as proposed in §1 N6).
This document fixes the design shared by all milestones and the M1 detail. M2–M5 each get a short design addendum at their start, based on this document.
`node:` paths are relative to the Node engine repository at tag `v0.1.0`.

## 1. Decisions needing user confirmation

| # | Topic | Proposal | Why | Alternative |
|---|---|---|---|---|
| N1 | Process model | **One engine thread per process** (tokio `current_thread` runtime with `LocalSet`), the same model as the Node engine. Multi-core = several processes behind the L4 load balancer, as today (Node R10.3) | The Node code relies on single-thread ordering everywhere (store observer → metadata hub → recorder called synchronously, microtask flushes, drain checks, waiter release order). Keeping it makes a 1:1 port possible, which keeps behavior identical and the port cheap (C1). The M1 comparison is per core anyway (requirements §7) | Multi-thread runtime: one process uses all cores, but every shared structure (HLS store, metadata hub, connection registry, drain) must be redesigned with locks or actors; ordering may differ from Node; more effort and risk. Can be a later, separate requirement |
| N2 | Performance work | Only the data-path choice in §4 (no copy of media bytes after the part is assembled, no garbage collector). No allocator change, no playlist cache, no other tuning before the M1 measurement | C1: measure first, optimize only if the comparison asks for it | — |
| N3 | Threads | All engine state and file reads (config, TLS files; synchronous std I/O) run on the engine thread. Log lines are formatted on the engine thread and queued (8 MiB bound) for the `log-writer` thread, which writes stdout; when the queue is full, new lines are dropped and counted, and `log::exit` waits at most 1 s for the queue (amended by `docs/20261207-2300_reliability-fixes_requirements.md` R1.1; the original synchronous write was not Node parity, review P-4). Helper threads: `log-writer`, `shutdown-watchdog` during shutdown (R1.9), and tokio's blocking pool (at most 512 threads, created on demand) used by DNS resolution (`getaddrinfo` in hyper's `HttpConnector`) of the hook and event client (`src/admission/hook.rs`) and the S3 client (`src/recording/storage/s3.rs`) and, from M4, by the recording `dir` store writes (M4 addendum M4-D1). TLS handshakes (rustls) run on the engine thread. FFmpeg sessions and probes are child processes, not threads (amended by `docs/20261208-2349_review-closeout_requirements.md` R3.9, review C-1) | Follows from N1; a stalled stdout reader must not stop the engine thread (R1.1) | — |
| N4 | External services | Hook, event receiver (and in M4 object storage): same timeouts, retries, fail-closed rules as Node, ported from the Node code | C3 | — |
| N5 | Scale assumptions | Same as Node: about 100 streams per core at 6 Mbps; no new scale target (C2) | — | — |
| N6 | Meaning of "a config that uses an unimplemented section or key fails at start" (requirements §6) | The full schema is accepted (including `transcode` and `recording` sections, as in `node:config.example.json:69-86`); start fails only when a value **enables** an unimplemented feature: `rtmp.proxyProtocol` / `rtmps.proxyProtocol` true (until M2), `transcode.encoder` other than `none` (until M3), `recording.storage` present (until M4) | `config.example.json` (a G2 deliverable) contains these sections with disabled values; rejecting the sections would reject the shipped example | Reject any presence of the sections |

## 2. Technology

| Item | Decision |
|---|---|
| Language and target | Rust stable (local toolchain 1.98), edition 2024; `rust-version` set in `Cargo.toml`; target `x86_64-unknown-linux-gnu` (G3) |
| Crate layout | One package `neolab-media-engine`: library (`src/lib.rs`, all modules) + binary (`src/main.rs`), so Rust tests can call modules like the Node in-process tests do |
| Async runtime | `tokio` (`rt`, `net`, `time`, `signal`, `io-util`, `macros`; from M3 `process` for the FFmpeg children, M3 addendum M3-D1; from M4 `fs` for the recording `dir` store, M4 addendum M4-D1; `test-util` for paused time in tests) with `LocalSet` |
| HTTP server and client | `hyper` 1.x + `hyper-util` + `http-body-util` (HTTP/1.1 keep-alive, as Node design §1). Client for hook and events: `hyper-util` legacy client with `hyper-rustls` |
| TLS | `rustls` with the `ring` provider, `tokio-rustls`; PEM via `rustls-pki-types`. Outbound trust roots: `webpki-roots` (Mozilla bundle, the same source as Node's bundled roots used by `fetch`) |
| JSON, URL | `serde_json`; `url` (WHATWG URL Standard, the same rules as Node `new URL`) |
| Other | `bytes`, `uuid` (v4), `hmac` + `sha2` (digest handshake; SigV4 in M4), `libc` (`getrusage` for `engine_process_cpu_seconds_total`, errno names) |
| Licenses (G1) | Checked in T3 with `cargo metadata` license fields against an allow-list: MIT, Apache-2.0, ISC, BSD-2-Clause, BSD-3-Clause, Unicode-3.0, Zlib, CDLA-Permissive-2.0 (`webpki-roots` data). Any other license is reported to the user before use |
| Lint | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` |

## 3. Port rules (how "identical" is kept)

- P1 **One-to-one module port.** Each Node file `node:src/<dir>/<name>.ts` in scope becomes `src/<dir>/<name>.rs` with the same functions, state machines, constants, log messages, log fields, close reasons and error texts. Each Rust file names its Node source file in its header comment. A ported module is ported in full (no "source rendition only" variants); only the features listed in §5 as later milestones are left out. Deviations are allowed only for ownership (`Rc<RefCell<…>>`, owned buffers) and the data path (§4), and must not change any observable output.
- P2 **Node semantics that leak into outputs are reproduced explicitly** (module `jsfmt` and `nodeerr`):
  - `Number.prototype.toFixed` (playlist durations `toFixed(5)` and `FRAME-RATE` `toFixed(3)`, `node:src/hls/playlist.ts:24,87`): JS rounds the exact binary value half-up; Rust `{:.N}` rounds half-to-even, so it is not used.
  - `String(number)` and `JSON.stringify` number output (integral values without `.0`, JS exponent form).
  - String length checks that use JS `.length` count UTF-16 code units.
  - JSON input: numbers are handled as `f64` with the JS checks (`Number.isInteger`, ranges); duplicate keys: last wins.
  - System errors: errno → Node code name (`ENOENT`, `EACCES`, `EISDIR`, `EADDRINUSE`, …) and Node's message forms where they reach stderr, logs or tests (for example `listen EADDRINUSE: …`; `node:test/metrics-process.test.ts:236`, `node:test/config.test.ts:463`, `node:src/config/index.ts:204`, `node:src/tls/index.ts:19`, `node:src/main.ts:199`).
- P3 **Event loop semantics.** One engine scheduler on the engine thread reproduces the Node order:
  - Timers (`setTimeout` / `setInterval`): a min-heap keyed by (deadline, creation sequence), driven by one tokio sleep, so timers with the same deadline fire in creation order as in Node.
  - Microtasks (`queueMicrotask`, promise continuations that Node code relies on, `node:src/hls/store.ts:777`, `node:src/metadata/hub.ts:258-266`): a microtask queue drained after every top-level callback (socket read, timer, HTTP request), before any other task runs.
  - `setImmediate` (shutdown ordering): runs after the current callback and its microtasks.
  - `Date.now` → an injectable `now` function at the same points as in the Node code.
- P4 **Logging.** JSON lines to stdout, formatted on the engine thread and written by the `log-writer` thread through a bounded queue (N3, R1.1), same redaction set as `node:src/log/index.ts`.
- P5 **Exit codes and stderr text** as in `node:src/main.ts`, with P2 error forms.
- P6 Header-name case is not significant (HTTP is case-insensitive); header values and status codes are identical.
- P7 **Socket write state.** Node logic reads `writableLength`, `writableNeedDrain` and `drain` (`node:src/rtmp/connection.ts:627`, `node:src/metadata/hub.ts:144,186-187,222,334,352-357`). Each RTMP socket and each metadata response has a user-space write queue with a byte count, the same high-water rule (Node default high-water mark of the stream type used), a need-drain flag and a drain notification. For the metadata response the body is fed from this queue; bytes count until hyper takes them. Checked by `metadata-slow` and `rtmp-protocol` (256 KiB backlog close).

## 4. Data path (N2)

- RTMP chunk reassembly copies each chunk payload once into the message buffer (`BytesMut`), then freezes it to `Bytes`.
- FLV tag bodies, NAL units and AAC frames are `Bytes` slices of that message (no copy).
- A part (`moof` + `mdat`) is assembled once into one contiguous `Bytes` (the second and last copy).
- A segment is the list of its part `Bytes` and is sent as a multi-chunk body with `Content-Length` (no concatenation copy). Init segments are `Bytes`.
- HTTP responses, metadata subscribers and (M4) uploads share these `Bytes` by reference count.
- Node does about three copies per part plus garbage collection (P4 report §6); this path does two copies and no collection.

## 5. Module map (M1)

| Rust module | Node source | M1 scope |
|---|---|---|
| `config` | `config/index.ts` | Full schema and validation; start rejections of N6 |
| `identity`, `log`, `tls` | same | Full |
| `rtmp` (`handshake`, `chunk`, `amf0`, `connection`, `server`, `lifecycle`, `sink`, `errors`) | same | Full except PROXY (`proxy.ts`, M2). The connect `_result` is identical to Node's, including the E-RTMP capability fields (`node:src/rtmp/connection.ts:448-459`, with `encoder: none`). Enhanced video/audio packets (E-RTMP), legacy HEVC id 12 and non-AAC audio close with `protocol_error` until M3 |
| `admission` | `admission/hook.ts` | Full, including ladder parsing and validation |
| `transcode` (`types`, `capacity`, `plan`) | same | Full for these three files: T1 rejection with capacity 0 (`encoder: none`, `node:src/transcode/capacity.ts:36-40`), the T2 plan call that the pipeline always makes (no transcoding for H.264 + AAC with an empty ladder, `node:src/media/pipeline.ts:218-238`). `probe`, `session`, `transcoder`, `command`, `mkv`, `flvreader` are M3 |
| `media` (`flv`, `avc`, `aac`, `bits`, `fmp4`, `timeline`, `scheduler`, `cutter`, `rendition`, `pipeline`, `errors`) | same | H.264 + AAC path in its final state (P6 timeline, P8 part rule, HDR rejection R3.21 through the H.264 VUI). `hevc`, `av1`, `srcaudio` and the E-RTMP parts of `flv` are M3 |
| `hls` (`store`, `playlist`, `waiters`) | same | Full (all rendition features; M1 inputs produce only the source rendition) |
| `http` (`server`, `bearer`, `close`) | same | Full (multi-value secrets included) |
| `control`, `events`, `metadata` | same | Full (metadata protocol v2, all message types) |
| `metrics` | same | All names except D1; transcoding and recording metrics exported with the values Node exports when the feature is unconfigured (for example both recording gauges read 0, `node:src/metrics/engine.ts:31`) |
| `main` | `main.ts` | Full except SIGHUP: logged at `info` and ignored until M2 |
| `recording`, `reload`, `transcode` (remaining files) | same | Not in M1 |
| `record: true` | — | Rejected by the ported Node logic because no storage is configured (R4.9) |

## 6. Verification design

### 6.1 Node repository changes (test tooling only, requirements S1)

On a branch `rust-port-harness` from `v0.1.0`; no file under `node:src/` changes.
- H1 Engine command parameter: when `ENGINE_BIN` is set, every spawn site (requirements F1) starts `ENGINE_BIN <args>` instead of `node dist/main.js <args>`; `ENGINE_IMAGE` (already exists) selects the container image.
- H2 Approved-difference switch (D3): when `ENGINE_BIN` is set, the assertions on the D1 metrics (`node:test/metrics-process.test.ts:53,97`) check only `rss` and the remaining metrics. The D2 container assertions change in M5.
- H3 Load tool `node:tools/loadtest/run.mjs`: `ENGINE_BIN` support; saturation = CPU utilization of the pinned engine computed from the scraped `engine_process_cpu_seconds_total` > 0.8 (D1), for both engines; the report's "engine ELU" column is replaced by that CPU utilization; the Node-only profile mode stays Node-only. `transcode-run.mjs` changes in M3.
- H4 Differential suite `node:test/diff/` (own vitest config, `npm run test:diff`), §6.3.
- H5 Example bridge for Rust tests: a small script that exposes `examples/playlist-builder/state.mjs` over stdin/stdout JSON, for Rust tests that compare reduced playlists (§6.2).

### 6.2 Method per Node test file

The traceability document maps all 68 files. Methods:
- **BB**: the Node black-box test runs against the Rust binary (`ENGINE_BIN`).
- **RT**: the Node test file (or the listed cases) is translated to one Rust test file with the same case names and expected values. The Node test helpers a file needs are translated with it (`tests/helpers/`); the owning task is named in the tasks document. Golden-hash checks inside these files are dropped (requirements F2) and covered by DF.
  - Rust tests use Node examples as subprocesses (G2 allows Node for tests): `examples/hook-server/server.mjs` started with `node`, the playlist builder through H5. The Node repository path comes from `NODE_ENGINE_DIR`.
- **DF**: differential scenario (§6.3).
- **RO**: Rust-only test, used only for (a) the P2 helpers (`jsfmt`, `nodeerr`) against vectors produced by Node, and (b) M1-only temporary behavior that no Node test covers: an enhanced (E-RTMP) packet closes with `protocol_error`; SIGHUP logs at `info` and the process keeps running; each N6 start rejection; (c) from M2: parity checks against the live Node module where the Node tests do not cover an observable output (M2 addendum §4); (d) from M3: child-process stdio and leak assertions (M3 addendum PD2, PD3).
- **NA**: not applicable, with a reason.

### 6.3 Differential suite (S4)

- Setup: both engines run with the same config (different ports), the same example hook server, `rtmp.maxIngestBitrate` = 0 (disabled) so the replay speed cannot trigger it.
- Input: recorded tag sequences replayed by the existing raw RTMP client (`node:test/helpers/rtmp-client.ts`, `ingest-compat.ts`) with the same tag order and chunking to both engines. Scenarios:
  - FFmpeg-generated FLV: H.264 30/60 fps, B-frames, `-g 250`, AAC 44.1/48 kHz, HE-AAC, mono.
  - The ingest-compat plan of `node:test/golden-replay.test.ts` (wrap, back step, config re-send, jump, restart, aggregates, AMF3, digest handshake).
  - A mid-stream resolution change; a variable-frame-gap stream (P8).
  - Ends: unpublish, disconnect.
  - Errors (compare the close): `node:test/fixtures/h264_pq.flv`, `h264_hlg.flv`, a malformed tag, a GOP over the maximum.
  - The `node:test/hls-e2e.test.ts` flows (timeouts including a video-only stream, close classification), compared on events and close log lines.
- Collection per engine: a metadata subscriber; every announced init, part and segment fetched at once and stored by key (rendition, msn, part index); the final playlists after `ENDLIST` (`llhls.m3u8` per rendition and `master.m3u8`); lifecycle events; control API connection list; the close log line.
- Normalization before comparison:
  - Identifiers: `connectionId`, `bootId`, `streamId` mapping, `hello` ids — each checked against its format (UUID v4 where Node uses `randomUUID`) and then replaced by a placeholder.
  - Times: `PROGRAM-DATE-TIME`, event timestamps, `durationMs`, last-media times, `remoteAddress` port.
  - Batching: metadata batches are flattened into the per-connection message sequence; heartbeats dropped. Event POST batches are flattened into the event sequence per connection; `stalled` / `recovered` are dropped (they depend on replay speed).
  - Passthrough media: no normalization (byte-identical).
- Determinism gate (T2): Node against Node at 1× and at maximum replay speed must give no difference before any Rust comparison is trusted. If Node-vs-Node differs, the difference is reported to the user (requirements S4 last item). T8 (Node vs Rust) uses maximum speed and 1× for the scenarios whose Node-vs-Node result was identical at both.
- M3 scenarios and the comparison rules T1–T5 for transcoded scenarios: M3 addendum §4.2 (passthrough gate at 1× and maximum speed; transcoded gate at 1×).
- M4: S6 and S12 also run with recording to a `dir` store; the recording comparison (compared and not-compared items, per-side checks) is M4 requirements Q2 (gate at 1× and maximum speed).

### 6.4 Comparison (requirements §7)

`npm run loadtest -- --mode capacity --steps <list>` from the Node repository with H3, with the same step list for both engines: once the Node engine (`v0.1.0` build), once `ENGINE_BIN` = the Rust release build (`cargo build --release`), same session, same pinned core. Report `docs/<date>_rust-port_M1-comparison_report.md`: per step CPU utilization, RSS, viewer lateness p50/p99 for both engines; capacity of each with its step size; machine and versions.

## 7. Risks

- R1 Size: M1 ports about 8.3k of the 11.8k Node source lines (some files only partly, for example E-RTMP parts of `flv.ts`), translates 33 test files (fully or partly) and about 2–3k lines of their helpers. Mitigation: tasks split by module group, each with its own acceptance.
- R2 A hidden arrival-time dependence in cutting would break byte identity. Mitigation: the determinism gate runs first.
- R3 hyper / rustls defaults differ from Node (keep-alive timeouts, TLS details). Accepted by requirements S3 unless a document or test states the value; such values are ported explicitly (for example the HTTPS handshake timeout = `rtmp.idleTimeoutMs`, `node:src/http/server.ts:244`).
- R5 Technology change (T6): the HTTP/1.1 servers use a small server of our own (`src/http/h1.rs`) instead of hyper's server, because hyper answers parse errors differently from Node, has no keep-alive idle timeout and other header limits. Its output was compared with the Node `http` server on 291 raw requests (status line, headers, body, close) with no difference. hyper stays the HTTP client (hook, events). Control and metadata servers (T7) reuse it.
- R4 Known deviation (found in T4a): RSA keys under 2048 bits and EC P-521 keys load in Node but the rustls ring provider cannot use them, so the Rust engine fails at start with Node's text `keyPath <p> is not a valid private key`. Accepted: the failure is at start, not at run time, and the key types are weak or rare; P-256, P-384, Ed25519 and RSA ≥ 2048 behave as Node. From M2 the same keys make a SIGHUP reload fail (all-or-nothing, the old certificate stays); accepted by the user on 2026-12-04 (M2 addendum M2-N1).
