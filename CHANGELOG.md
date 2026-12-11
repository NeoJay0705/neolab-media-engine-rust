# Changelog

Visible means: the external contracts (hook, lifecycle events, control API, metadata protocol, LL-HLS output, recording
objects, health, metrics, TLS, config schema and path, `--config` flag) and process behaviour (exit codes, log lines and
fields, signals, resource limits, child processes). Operator details: `docs/operations.md`.

## 0.3.0 — 2026-12-12

HLS window and retention (`docs/20261210-1653_hls-retention_requirements.md`). Config change: a config that sets
`hls.extraWindowSegments` fails at start; set `hls.windowSec` instead. Rolling back to `v0.2.0` needs the config back
as well (`v0.2.0` rejects `hls.windowSec` as an unknown key). No dependency or image change.

| Commit | Change | Visible effect |
|---|---|---|
| `88d9eb9` | Window by seconds; `hls.extraWindowSegments` removed (H1, H5) | New key `hls.windowSec` (integer seconds, default 3 × `hls.maxSegmentDurationSec`, at least that, at most 2147483; not reloadable, a reload lists it in `ignored`): the playlist lists the newest complete segments whose sum reaches it. A config that sets `hls.extraWindowSegments` fails the config check (`hls.extraWindowSegments: unknown key`); replace `extraWindowSegments: n` by `windowSec` (for example 3 × TD + n × S) |
| `9142c29` | Availability after a segment leaves the playlist (H2, H3) | A removed segment and its parts stay readable until the HLS availability deadlines (rfc8216bis-22 §6.2.2) plus 5 s instead of a fixed 3 × TD; memory bound and examples in `docs/operations.md` §6 |
| `a8a47e6` | Longest playlist counted only for listed segments (review fix) | None |
| (this release) | Version 0.3.0 | None |

## 0.2.0 — 2026-12-09

Reliability fixes (`docs/20261207-2300_reliability-fixes_requirements.md`, R1) and the pre-admission RTMP limit
(`docs/20261208-2349_review-closeout_requirements.md`, R3.1). No dependency, image or default config change.

| Commit | Change | Visible effect |
|---|---|---|
| `d9da064` | Log lines go through a bounded queue to a writer thread (R1.1) | New metric `engine_log_lines_dropped_total`; when stdout does not take output, lines are dropped and one `warn` line `log lines dropped` (field `count`) follows once output flows; queued lines are written before exit |
| `8610d82` | A panic escaping an engine task ends the process (R1.3) | `error` line `uncaught error` (field `error`), stderr line `error: uncaught error: <message>`, exit code 1 |
| `e7a2c36` | Shutdown watchdog thread (R1.9) | After the drain wait, shutdown must end within (`recordingFlushTimeoutMs` with recording) + 2 × `flushTimeoutMs` + 2 s; otherwise `error` line `shutdown deadline exceeded` and exit code 1 |
| `15e2ddb` | Open-file limit, listen backlog, accept errors, signal handlers (R1.4, R1.5, R1.12) | Soft `RLIMIT_NOFILE` raised to the hard limit at start; every TCP listener uses backlog 1024 (or the kernel's `somaxconn`); accept errors log at most one `error` line per listener per 5 s with field `count`; SIGTERM/SIGINT are handled from before the first `listening` line |
| `185b222` | Transcoder sessions are freed; FFmpeg children die with the engine (R1.2, R1.8) | FFmpeg session and probe children get `PR_SET_PDEATHSIG` `SIGKILL`; an `ffmpegPath` wrapper must `exec` FFmpeg, or FFmpeg can outlive it; memory no longer grows with transcoder restarts |
| `fbea4cd` | Held HLS requests indexed by connection (R1.6) | None (release order unchanged) |
| `a2a4fcc` | Timer config bounds (R1.10) | Every millisecond timer key accepts at most 2147483647 and `hls.maxSegmentDurationSec` at most 715827; a larger value fails the config check at start (exit 1) and at reload (`warn` line `config reload failed`, old config kept) instead of acting as 1 ms |
| `79bfc97` | Monotonic clock for durations (R1.7) | None, except that a wall-clock step no longer changes timeouts, retries, back-off or grace periods |
| `aa00908` | Review corrections to R1 | Watchdog budget as in `e7a2c36` (cancelled after the shutdown steps); otherwise none |
| `86517bb` | Watchdog decides the exit code once expired (R1.9) | After `shutdown deadline exceeded` the exit code is always 1 |
| `955974a` | Watchdog `cancel` result must be used (tests) | None |
| `95eb964` | Pre-admission RTMP limit (R3.1) | Before a publish is admitted, an RTMP message longer than min(64 KiB, `rtmp.maxMessageBytes`), or incomplete messages that together buffer more than that, close the connection with `protocol_error`; after admission the limits are `rtmp.maxMessageBytes` per message and twice that buffered, as before |
| (this release) | Version 0.2.0 | None |

## 0.1.0

Behaviour-identical port of the Node engine `v0.1.0`, with the approved differences of
`docs/20261204-1158_rust-port_requirements.md` §5 and the TLS key types of `docs/operations.md` §10.
