# review-closeout — design

Status: DRAFT (2026-12-09). Requirements: `docs/20261208-2349_review-closeout_requirements.md` (CONFIRMED rev 4).
Tasks: `docs/20261209-0030_review-closeout_tasks.md`.

## 1. Requirement corrections found while designing

- R3.9 names `docs/architecture-overview.md`, which is not tracked in the repository. The tracked place for the
  thread list is design note N3 of `docs/20261204-1255_rust-port_design.md`; R3.9 is met there.

## 2. Design decisions

| ID | Req | Decision |
|---|---|---|
| D1 | R3.1 (a) | `ChunkParser` gets two limits, the message limit and the incomplete-bytes limit, held in `Cell`s. `ChunkParserOptions` gains `initial_limit: Option<usize>`: when set, both limits start at min(`initial_limit`, `max_message_bytes`); otherwise they are `max_message_bytes` and 2 × `max_message_bytes` as today (other users of the parser, `tests/chunk.rs`, are unchanged). `pub fn lift_limit(&self)` sets the full limits; `pub fn buffered_bytes(&self) -> usize` reports incomplete-message bytes (tests, fuzz). `RtmpConnection::new` passes `initial_limit: Some(PRE_ADMISSION_LIMIT)` (65536, a `pub const` in `src/rtmp/connection.rs`). The admitted path calls `lift_limit()` before `self.parser.resume()` (`src/rtmp/connection.rs:1066`). Violations keep the existing error texts and close as `protocol_error`. Input buffered during the hook is unparsed (parser and socket are paused, `connection.rs:850-853`), so a publish pipelined with a large video message passes |
| D2 | R3.1 (b) | The per-connection fixed buffers are measured, not only derived: RSS delta of N pre-admission connections (plain and RTMPS), each holding a 64 KiB incomplete message, against N idle ones. The doc gives the measured value per connection with the code constants that explain it (read chunk 64 KiB `src/netsock.rs:45`, one partial chunk up to `MAX_CHUNK_SIZE` `src/rtmp/chunk.rs:39`, handshake, TLS buffers) |
| D3 | R3.2 | A `cargo-fuzz` crate in `fuzz/` with its own `[workspace]` (not a member of the main package), depending on `neolab-media-engine` by path. Targets: `rtmp_session` (input = the client's byte stream to an in-process engine over loopback TCP), `rtmp_publish` (the target first sends a fixed valid handshake, `connect`, `createStream`, `publish`, waits for `NetStream.Publish.Start`, then sends the input as the continuation of the chunk stream), `rtmp_chunk` (`ChunkParser` alone, input split into pushes by its first bytes, both limit modes, asserts `buffered_bytes()` ≤ the active incomplete-bytes limit after every push), `proxy` (`ProxyParser`, asserts whole-input and split-input results are equal). The in-process engine is started once per fuzz process on a current-thread runtime and wired as `main.rs` wires it for these parts: real `RtmpServer`, real media pipeline and HLS store, `transcode.encoder: none`, recording off, an in-process hook stub that allows every publish. After sending an input the target closes its write half and waits until the engine closes the connection or 500 ms pass without engine output. A panic hook calls `std::process::abort`, so caught panics are findings too (`resume_unwind` of `js_throw` does not run the hook). Fuzz builds keep debug assertions, so overflow panics. Runs: `cargo +nightly fuzz run <t> -- -max_total_time=900 -timeout=5 -rss_limit_mb=2048`. Seeds: a committed generator (`fuzz/` binary or script) writes one complete publish session per codec (AVC + AAC, HEVC, AV1, Opus, FLAC, AC-3, E-RTMP multitrack) into the ignored `fuzz/corpus/`; seed files are not committed. CI: a step `cargo check --manifest-path fuzz/Cargo.toml --locked` keeps the targets compiling (if `libfuzzer-sys` does not check on stable, the step uses the nightly toolchain; T2 shows which) |
| D4 | R3.2 fixes | Each finding: the smallest fix in the engine; a regression test in `tests/fuzz_regressions.rs` with the input as a byte literal, asserting no panic and the expected close reason; the Node black-box suite passes after the fixes (valid input keeps its output) |
| D5 | R3.4 | Stand-in: engine and FFmpeg pinned (`taskset`, inherited by FFmpeg) to two CPUs on different physical cores, their SMT siblings left idle; publishers (FFmpeg `-re -c copy` of the 1080p sample), the metadata subscriber and nothing else on other cores. Metric: source part lag = receive time of the rendition-0 `part` metadata message − (its segment's `programDateTime` + the durations of the parts up to and including it), metadata `batchMaxWaitMs` 1; p99 per run. Transcoder failures from `engine_transcoder_failures_total`. Ladder 480p + 160p, `maxEncoders` 6, 3 streams (2 if the baseline fails), 15 s warm-up, 60 s hold, 3 runs per variant. Wrapper: `#!/bin/sh` / `exec nice -n 10 ffmpeg "$@"` as `transcode.ffmpegPath` |
| D6 | R3.6 | Passthrough, 20 streams of the 6 Mbit/s sample (≈ 15 MB/s recorded), engine pinned to one CPU; MinIO in Docker pinned to other cores; same run without `recording.storage`. Result: engine CPU and RSS delta per recorded MB/s, then the value at the planned node loads |
| D7 | R3.10 | Certificates: self-signed RSA-2048 and P-256 (openssl). Engine with `rtmps` and `proxyProtocol` on, pinned as D5, one live passthrough stream. Load tool (Python asyncio) on other cores: per connection a PROXY v1 line and one canned ClientHello (captured once from `ssl.SSLObject` with defaults: TLS 1.3, X25519), reads the first server flight or 200 ms, closes. CPU per ClientHello = engine CPU delta ÷ ClientHellos at a fixed sub-saturating rate (30 s). Stall rate: for the recommended key, raise the rate in steps until the source part lag p99 (D5 metric) exceeds 500 ms or the tool's maximum is reached; report the step |
| D8 | R3.3, R3.5, R3.7, R3.8, R3.1 (b), R3.4 / R3.6 / R3.10 results | `docs/operations.md`: header (approved difference R3.1), §1 (I-10), §3 (R3.3 readiness, autohealing on `/health/live`, C-3), §6 (R3.1 memory term, R3.3 sizing, I-1, I-3), §8 (R3.3 alert, R3.7), §10 (R3.10), §11 (R3.4, I-6, I-7, C-6), §12 (R3.5), §13 (I-11). Capacity report: R3.1 term, R3.4, R3.6 and R3.10 results. Design note N3 (R3.9). Written by the main agent |

Not changed: engine defaults, `config.example.json`, external contracts other than the approved R3.1 limit.

## 3. Verification (why each stays)

| Check | Why it is needed |
|---|---|
| R3.1 tests (over-limit before admission closes; pipelined publish + > 64 KiB video passes; after admission up to `maxMessageBytes` passes; bytes bound) | The three behaviors of the requirement and its approved risk (legitimate clients) |
| D2 RSS measurement | The doc value must be the real per-connection cost |
| Fuzz run logs ≥ 15 min per target after the last fix, regression tests | R3.2 acceptance |
| Full `cargo test`, clippy, fmt, Node black-box suite | Fixes must not change valid behavior |
| D5–D7 tables | R3.4, R3.6, R3.10 acceptance |
| Doc statements checked against cited code | R3.3, R3.5, R3.7, R3.8, R3.9 acceptance |
