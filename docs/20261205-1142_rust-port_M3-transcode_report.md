# Rust port M3: transcoding report (M3-T5)

Status: **PARTIAL**. The DF runs and the CPU R5.13 runs are complete. The GPU R5.13 runs are pending: the NVIDIA driver currently reports "Driver/library version mismatch" after an OS package update, so the machine needs a reboot first.

Design: `docs/20261205-0030_rust-port_M3-design.md` §4 (the R5.13 row) and §4.2 (rules T1–T5). P9 reference figures: Node repository `docs/media-engine-core_P9-abr-ertmp_report.md`. The raw results are not committed.

## 1. Setup

- The Rust engine is the release build of `0f7239a`.
- The Node engine is `v0.1.0` (`dist/main.js`). The Node test tooling is at `rust-port-harness` `7679fbe`.
- The machine has 8 cores / 16 threads (6 cores / 12 threads for the engine and FFmpeg) and FFmpeg 6.1.1 (libx264, libx265, libsvtav1, libopus).
- Load tool layout, as in P9: the tools run on CPUs 0, 1, 8 and 9. The engine and its FFmpeg children share the other 12 threads.

## 2. Differential suite, transcoded scenarios (Node A vs Rust B, speed 1)

Command, run twice (two separate runs): `DIFF_ENGINE_B=<rust release binary> DIFF_SCENARIOS=S15,S16,S17,S18 npm run test:diff`.

| Scenario | Content | Run 1 | Run 2 |
|---|---|---|---|
| S15 | H.264 720p30 + AAC, ladder 480 / 360 | IDENTICAL | IDENTICAL |
| S16 | HEVC + AAC, compat rendition | IDENTICAL | IDENTICAL |
| S17 | AV1 + AAC, compat rendition | IDENTICAL | IDENTICAL |
| S18 | H.264 + Opus (audio transcoded to AAC), ladder 360 | IDENTICAL | IDENTICAL |

- The source renditions of S15–S17 were byte-identical under T1. S18 renditions were compared by structure under T5.
- Object counts (init / part / segment) were equal in every rendition.
- The byte equality of transcoded objects changes from run to run. For example, S18 rendition 1 was 25/25 byte-equal parts in run 1 but 1/25 in run 2. FFmpeg's bytes are not reproducible run to run, so only the structure rules T2–T4 are meaningful for them. This confirms the reason for rule M3-C2.

## 3. R5.13, Rust engine, CPU encoder

Commands: `ENGINE_BIN=<rust release binary> npm run loadtest -- --mode transcode --encoder cpu --max-encoders 60 --source h264|hevc --source-fps 30|60`. The tool's defaults apply: warm-up 15 s, hold 60 s, a latency limit of 500 ms and an fps ratio of 0.95. The ladder is 720 / 480 / 360 at 30 fps.

Latency is p50 / p95 / max in ms, overall across renditions.

### H.264 1080p30 (3 encoders per stream)

| Streams | p50 / p95 / max | Lowest fps | FFmpeg % of one core | Outcome |
|---|---|---|---|---|
| 1 | 93.3 / 115.6 / 116.3 | 29.995 | 110 | ok |
| 2 | 93.7 / 116.0 / 117.9 | 29.995 | 221 | ok |
| 3 | 95.6 / 118.8 / 122.0 | 29.995 | 333 | ok |
| 4 | 97.7 / 120.9 / 129.5 | 29.995 | 455 | ok |
| 5 | 99.3 / 122.7 / 131.4 | 29.995 | 567 | ok |
| 6 | 101.0 / 125.7 / 141.4 | 29.995 | 692 | ok |
| 7 | 103.9 / 128.3 / 135.2 | 29.995 | 836 | ok |
| 8 | 114.3 / 136.7 / 162.8 | 29.995 | 1008 | ok |
| 9 | 924.4 / 1341.6 / 1532.4 | 29.995 | 1032 | stop: `encoder_errors` (input backlog), `latency` |

### HEVC 1080p30 + compat (4 encoders per stream)

| Streams | p50 / p95 / max | Lowest fps | FFmpeg % | Outcome |
|---|---|---|---|---|
| 1 | 102.9 / 142.2 / 162.6 | 29.995 | 215 | ok |
| 2 | 105.5 / 130.9 / 165.5 | 29.995 | 437 | ok |
| 3 | 109.2 / 133.0 / 154.0 | 29.995 | 653 | ok |
| 4 | 460.2 / 1230.4 / 1398.5 | 29.995 | 899 | stop: `encoder_errors` (input backlog), `latency` |

### H.264 1080p60 source (ladder at 30 fps)

| Streams | p50 / p95 / max | Lowest fps (transcoded) | FFmpeg % | Outcome |
|---|---|---|---|---|
| 1 | 28.1 / 31.1 / 31.5 | 29.995 | 108 | ok |
| 2 | 29.6 / 32.3 / 34.3 | 29.995 | 219 | ok |
| 3 | 30.4 / 35.0 / 38.3 | 29.995 | 335 | ok |
| 4 | 30.7 / 34.6 / 41.6 | 29.995 | 460 | ok |
| 5 | 31.6 / 38.3 / 46.1 | 29.995 | 594 | ok |
| 6 | 33.8 / 43.8 / 50.8 | 29.995 | 714 | ok |
| 7 | 39.6 / 50.7 / 57.1 | 29.995 | 889 | ok |
| 8 | 821.2 / 1188.8 / 1339.6 | 29.995 | 1008 | stop: `encoder_errors` (input backlog), `latency` |

### Comparison with P9 (Node, same machine)

| Case | P9 capacity | Rust capacity | P9 worst p95 | Rust worst p95 |
|---|---|---|---|---|
| CPU H.264 1080p30 | 8 | 8 | 145 ms (over all CPU runs) | 136.7 ms |
| CPU HEVC + compat 1080p30 | 3 | 3 | | 142.2 ms |
| CPU H.264 1080p60 | 7 | 7 | 48 ms at 7 | 50.7 ms |

- **Result:** R5.13 is **met** for CPU. p95 stayed at or below 500 ms at every admitted step before the stop condition. The worst value was 142.2 ms.
- **Capacity:** it equals P9. The first failing step fails for the same reason as in P9 (input backlog of the newest stream).
- **Engine CPU:** the engine itself used 1–14 % of one core; FFmpeg used the rest.

## 4. R5.13, Rust engine, GPU encoder (pending)

Runs to do after the reboot, as in P9:
- GPU H.264 1080p30 and GPU HEVC 1080p30 (`--encoder gpu --max-encoders 8`);
- GPU H.264 1080p60.

The same reboot is needed for the BB case `transcode-process` "gpu with the real ffmpeg on this machine starts", which is currently skipped by its NVENC guard.
