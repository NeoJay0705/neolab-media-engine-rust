# rust-port — Traceability

Status: CONFIRMED by the user on 2026-12-04.

Requirements §8. Design §6.2 defines the methods: **BB** (Node black-box test against the Rust binary), **RT** (Node test file translated to a Rust test file, same cases and expected values), **DF** (differential scenario, design §6.3), **RO** (Rust-only test, design §6.2), **NA** (not applicable, reason given). `node:` paths are relative to the Node engine repository at `v0.1.0`. Test files are relative to `node:test/`.

## 1. Node test files (68)

Golden-hash checks inside RT files are dropped (requirements F2) and covered by DF. "M1 part" means the cases that exercise H.264 + AAC, legacy RTMP and unconfigured transcoding/recording; the remaining cases move to the milestone shown.

| File | Cases | Milestone | Method | Note |
|---|---|---|---|---|
| admission.test.ts | 6 | M1 | RT | includes `transcode: []`; the case "example hook server answers 401 …" (line 141) is NA: it tests the Node example, which stays in the Node repository (G2) |
| amf0.test.ts | 6 | M1 | RT | |
| audio-source.test.ts | 18 | M3 | RT | Opus/FLAC/AC-3 |
| bearer.test.ts | 2 | M1 | RT | multi-value secrets |
| chunk.test.ts | 19 | M1 | RT | |
| codec-config.test.ts | 26 | M1 part, M3 rest | RT | M1 cases: the H.264 entries of the loops at lines 91 and 126; lines 104, 139 (H.264 input), 314, 417. Rest (HEVC, AV1, E-RTMP Metadata packets) M3 M3: the golden hashes of lines 139, 190, 385, 400 are covered by the RO bare-pipeline parity (M3 addendum §4) |
| config.test.ts | 53 | M1 | RT | full schema in M1 |
| cutter.test.ts | 14 | M1 | RT | |
| ertmp-connect.test.ts | 5 | M1 part, M3 rest | RT | M1 cases: lines 29, 54, 59, 76 (`_result` is identical in M1, design §5); line 46 (`encoder` cpu/gpu) M3 |
| ertmp-parse.test.ts | 34 | M3 | RT | the golden hashes of lines 244, 269 are covered by the RO bare-pipeline parity (M3 addendum §4) |
| events.test.ts | 13 | M1 | RT | |
| golden-replay.test.ts | 1 | M1 | DF | the ingest-compat plan is a DF scenario; the hash is NA (F2) |
| hls-e2e.test.ts | 8 | M1 | DF | all checks are externally observable; its flows are DF scenarios (design §6.3), so `helpers/e2e.ts` is not translated; from M3 `startFull` of `helpers/e2e.ts` is translated for multitrack and transcode-capacity (M3-T2) |
| hls-http.test.ts | 32 | M1 | RT | fake clock into the store |
| log.test.ts | 6 | M1 | RT | |
| main.test.ts | 4 | M1 | BB | |
| media-aac.test.ts | 32 | M1 | RT | |
| media-parse.test.ts | 9 | M1 | RT | |
| media-pipeline.test.ts | 18 | M1 | RT | |
| media-timeline-pipeline.test.ts | 23 | M1 | RT | |
| media-timing.test.ts | 8 | M1 | RT | |
| metadata-filter.test.ts | 4 | M1 | RT | |
| metadata-hub.test.ts | 13 | M1 | RT | |
| metadata-slow.test.ts | 7 | M1 | RT | |
| metadata-v2.test.ts | 6 | M1 | RT | `hls` and `metadata` are ported in full in M1 (design P1); uses the playlist builder through H5 |
| metrics-process.test.ts | 4 | M1 | BB | D1 switch (design H2) |
| metrics-registry.test.ts | 6 | M1 | RT | without the D1 metrics; the case "the strict parser rejects malformed text" (line 62) is NA: it tests the test helper |
| multitrack.test.ts | 12 | M3 | RT | |
| p2-backend.test.ts | 2 | M1 | BB | |
| p2-process.test.ts | 9 | M1 | BB | |
| p2-tls.test.ts | 6 | M1 | BB | |
| p3-process.test.ts | 2 | M1 | BB | |
| p5-output.test.ts | 14 | M1 | RT | uses the playlist builder through H5 |
| p5-process.test.ts | 11 | M1 | BB | |
| p7-reload.test.ts | 1 | M2 | BB | |
| proxy.test.ts | 15 | M2 | RT | |
| recorder.test.ts | 20 | M4 | RT | |
| recording-hub.test.ts | 5 | M4 | RT | |
| recording-process.test.ts | 8 | M1 part, M4 rest | BB | M1 cases: line 95 (`record: true` without storage → `rejected`) and line 221 (recording disabled: metrics exist, gauges 0). M4: the 7 engine cases are BB; the case at line 75 calls Node's `callHook` in-process and never starts the engine, so its six hook bodies are RT (M4 requirements S3) |
| recording-storage.test.ts | 20 | M4 | RT | |
| reload.test.ts | 18 | M2 | RT | |
| renditions-http.test.ts | 12 | M1 | RT | `hls` ported in full in M1 (design P1) |
| rendition.test.ts | 16 | M3 | RT | follower renditions |
| rtmp-close.test.ts | 2 | M1 | RT | |
| rtmp-lifecycle.test.ts | 9 | M1 | RT | |
| rtmp-limits.test.ts | 15 | M1 | RT | |
| rtmp-protocol.test.ts | 23 | M1 | RT | |
| rtmp-proxy.test.ts | 13 | M2 | RT | |
| rtmp-timeouts.test.ts | 3 | M1 | RT | |
| scheduler.test.ts | 12 | M1 | RT | |
| store-observer.test.ts | 14 | M1 | RT | |
| timeline.test.ts | 35 | M1 | RT | |
| transcode-audio-config.test.ts | 5 | M3 | RT | |
| transcode-capacity.test.ts | 24 | M1 part, M3 rest | RT | M1 cases: line 128 (`encoder: none` → every non-empty ladder rejected) and line 140 (`maxEncoders` ignored for `none`) |
| transcode-command.test.ts | 13 | M3 | RT | |
| transcode-mkv.test.ts | 7 | M3 | RT | |
| transcode-plan.test.ts | 11 | M1 | RT | `transcode/plan` is ported in M1 (design §5) |
| transcode-process.test.ts | 8 | M3 | BB | |
| transcode-session.test.ts | 12 | M3 | RT | |
| transcode-transcoder.test.ts | 16 | M3 | RT | |
| e2e/container.test.ts | 5 | M5 | BB | D2 switch (M5-D9): with `ENGINE_BIN` set, case 1 expects `/app` to hold only `neolab-media-engine` |
| e2e/ertmp-e2e.test.ts | 2 | M3 | BB | |
| e2e/ingest-compat.test.ts | 1 | M1 | BB | |
| e2e/metadata-builder.test.ts | 2 | M1 (V1), M3 (V7) | BB | |
| e2e/playback.test.ts | 1 | M1 | NA | in-process Chrome playback; the same check runs as BB in `e2e/ingest-compat` and `e2e/metadata-builder` V1 |
| e2e/recording-s3.test.ts | 5 | M4 | RT | against the same local S3-compatible service |
| e2e/recording-vod.test.ts | 1 | M4 | BB | |
| e2e/transcode-e2e.test.ts | 10 | M3 | BB | |

Totals: 68 files, 797 cases (inventory of 2026-12-04). M1: 46 files fully or partly (BB 10, RT 33, DF 2, NA 1), plus the RO tests below.

## 2. Rust-only tests (M1)

| Test | Why |
|---|---|
| `jsfmt`, `nodeerr` against Node-produced vectors | design P2 |
| enhanced (E-RTMP) packet → `protocol_error` | M1-only behavior (requirements §6), no Node test; removed in M3 (M3-T1) |
| SIGHUP → `info` log, process keeps running | M1-only behavior, no Node test; removed in M2 (reload) |
| each N6 start rejection (exit code 1, stderr) | M1-only behavior, no Node test; the `proxyProtocol` rejections are removed in M2, the `transcode.encoder` one in M3 (M3-T3), the `recording.storage` one in M4 (M4-T3) |

M2 (addendum `docs/20261204-2135_rust-port_M2-design.md` §4):

| Test | Why |
|---|---|
| `ProxyParser` parity with the live Node parser (test headers, seeded mutations, address corpus) | byte-level edges and Node address forms not in `proxy.test.ts` |
| peer-address form (`%<ifname>` for link-local peers) | M2-N2, no Node test |
| `ignoredKeys` parity with the live Node module | `ignored` log field; `reload.test.ts` covers few key paths |
| header timer cleanup (`tests/handshake_timers.rs`) | leaked timers are invisible to Node tests |
| `tests/main_proxy.rs` (release binary) | PROXY path, TLS over the prefixed stream and `close()` with pending sockets in the binary; no BB file exists in Node |

M3 (addendum `docs/20261205-0030_rust-port_M3-design.md` §4):

| Test | Why |
|---|---|
| parser parity with the live Node modules (`flv` E-RTMP, `hevc`, `av1`, `srcaudio`; seeded mutations) | byte-level edges outside the RT cases |
| bare-pipeline event parity with the live Node pipeline (hvc1 / av01 fixtures, `ertmp-parse:269` stream, multitrack edge sequences) | replaces the 6 dropped golden hashes of codec-config and ertmp-parse |
| `mkv` bytes and `command` arguments equal to the live Node modules | FFmpeg contract (requirements S2) |
| child-process stdio and leak assertions in the transcode-session rig | socketpair FDs, blocking child ends, no extra FD, no zombie, no active timer (design §6.2 RO (d)) |

M4 (addendum `docs/20261205-1530_rust-port_M4-design.md` §3):

| Test | Why |
|---|---|
| recorder rig: after the final index, a dropped final index and `close()`, the recorder holds no connection state, no item and no bytes, and no recorder timer is active | M4-D5: leaked connection state or timers per recorded stream are invisible to every functional test |

## 3. Node requirements

| Requirement | Milestone | Verified by |
|---|---|---|
| R2.1–R2.3 identities | M1 | BB p2-process, main; RT rtmp-lifecycle; DF (identifier formats) |
| R3.1, R3.3–R3.6 ingest, timeouts | M1 | RT rtmp-timeouts, rtmp-close, media-parse; DF (hls-e2e flows) |
| R3.2 RTMPS | M1 | BB p2-tls |
| R3.7, R3.8 limits | M1 | RT rtmp-limits; BB p5-process |
| R3.9 PROXY | M2 | RT proxy, rtmp-proxy (no BB case exists in Node); RO parser parity, `main_proxy` |
| R3.10–R3.16 ingest compatibility | M1 | RT timeline, media-timeline-pipeline, media-aac, media-timing, rtmp-protocol; BB e2e/ingest-compat; DF |
| R3.17–R3.20 E-RTMP | M1: connect `_result` (RT ertmp-connect, 4 cases), enhanced packets → `protocol_error` (RO); M3: full | M3: RT ertmp-*, multitrack, audio-source; BB e2e/ertmp-e2e; RO parser and pipeline parity; DF (M3 passthrough) |
| R3.21 HDR | M1 (H.264), M3 (HEVC, AV1, E-RTMP Metadata) | RT codec-config; DF (M3: HDR HEVC / AV1 / `colorInfo` close scenario) |
| R4.1–R4.7 admission, backend | M1 | RT admission, transcode-plan; BB p2-backend, p2-process |
| R4.8 transcoding capacity | M1: T1 with capacity 0; M3: full | M1: RT transcode-capacity (2 cases); M3: RT transcode-capacity; BB transcode-process |
| R4.9 `record` | M1: rejected without storage; M4: full | M1: BB recording-process (line 95); M4: BB recording-process |
| R5.1–R5.4, R5.7, R5.8 LL-HLS output | M1 | RT cutter, scheduler, hls-http, media-pipeline, store-observer; DF |
| R5.5, R5.6 Shield credential, HTTP TLS | M1 | BB p2-tls; RT bearer |
| R5.9–R5.15 renditions, transcoding | M1: source rendition, `master.m3u8`, plan; M3: full | M1: RT renditions-http, metadata-v2, transcode-plan; M3: RT rendition, transcode-*; BB transcode-process, e2e/transcode-e2e; RO mkv / command parity, session stdio / leak; DF (M3 transcoded, rules T1–T5); R5.13: M3 load runs (gpu, cpu) |
| R5.16–R5.19 recording | M4 | RT recorder, recording-*; BB recording-process, e2e/recording-vod; RO recorder rig (M4 addendum §3); DF S6, S12 with recording (M4 requirements Q2) |
| R6.1–R6.3 events | M1 (M3: `limit_exceeded` at T2) | RT events, rtmp-lifecycle; BB p2-process; DF |
| R7.1–R7.8 metadata | M1 (M3: transcoded renditions and gaps produced; M4: recording messages) | RT metadata-*, p5-output; BB p3-process, e2e/metadata-builder V1; DF. M4: RT recording-hub; DF S6, S12 with recording (recording messages) |
| R8.1, R8.2 control API | M1 | BB p2-process, p2-backend, p3-process |
| R9.1–R9.6 lifecycle, drain | M1 (M4: recording flush on shutdown) | BB main, p2-process, p5-process. M4: BB recording-process |
| R9.7 credential reload | M2 | BB p7-reload; RT reload; RO `ignoredKeys` parity |
| R10.1, R10.4, R10.7 metrics, logs | M1 (minus D1) | BB metrics-process, p5-process; RT metrics-registry, log |
| R10.6 operational metrics | M1 (M2: reload metric; M3: transcoding values; M4: recording values) | M1: BB p5-process, recording-process (line 221). Later: BB p7-reload, transcode-process, recording-process |
| R10.2, R10.3, R10.5 load tools, measurement | M1 | Node load tool with design H3; requirements §7 report |
| R10.8 transcoding measurement | M3 | Node transcoding load tool (`ENGINE_BIN`; text line names the engine CPU instead of ELU, M3-T0b) |
| R15.1–R15.6 packaging, CI | M5 | BB e2e/container 5/5 with the GPU case from a cold CUDA cache, uid 1000, no Node.js in the image (M5 design V1); `ci` run on GitHub with the GPU skip reason (V2); manually started `e2e` run (V3); `docs/operations.md` §13 against the `Dockerfile` and workflows (V4); annotated tag `v0.1.0` on the accepted commit (V6) |
