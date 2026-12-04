# rust-port — Requirements

Status: CONFIRMED by the user on 2026-12-04 (round 2, all pending items accepted). Round 1 answers by the user on 2026-12-04 are in §2. Round 2 applies the read-only review (review-agent-fable, findings F-01–F-20).
Reference implementation: the TypeScript engine `neolab-media-engine` (sibling repository), called "the Node engine". Paths starting with `node:` are relative to its git root.

## 1. Goal

Replace the Node engine with a Rust implementation that has the same external behavior (§4), to remove the garbage collection and Buffer cost that Node needs tuning for (Node P4 profile: GC 39 %, Buffer allocation/copy about 24 % of busy time, `node:docs/media-engine-core_P4-observability-loadtest_report.md` §6). Whether capacity per core improves is measured (§7) and decided at the M1 go/no-go (§6).

## 2. Confirmed (round 1)

- C1 Motivation: reduce optimization effort.
- C2 No fixed capacity target; a measured Node-vs-Rust comparison is a deliverable.
- C3 Behavior-identical replacement (scoped by §4 and the approved differences in §5).
- C4 Location: this repository.
- C5 Acceptance reuses the existing Node engine tests as black-box checks (scoped by §8; the golden hashes are not reusable, F2 below).
- C6 Delivery is phased (§6).

## 3. Facts (verified against the Node engine at tag `v0.1.0`)

- F1 The Node engine has 68 test files (about 18.8k lines). 16 files (about 3.9k lines) start the engine process (`node dist/main.js`) or the container image: `main`, `metrics-process`, `p2-backend`, `p2-process`, `p2-tls`, `p3-process`, `p5-process`, `p7-reload`, `recording-process`, `transcode-process`, and `e2e/` `container`, `ertmp-e2e`, `ingest-compat`, `metadata-builder`, `recording-vod`, `transcode-e2e`. The other 52 files call Node engine modules in-process. The black-box files also import Node engine sources and `examples/` as test-client code (for example `node:test/helpers/harness.ts:7-10`), and start the engine at several spawn sites (`node:test/helpers/process.ts:122`, `node:test/main.test.ts:9,59`, `node:test/p2-tls.test.ts:82`, `node:test/p2-backend.test.ts:103`, `node:test/transcode-process.test.ts:58,68`).
- F2 `node:test/golden/v5-hashes.json` holds hashes of internal pipeline events keyed by in-process test names, valid for one FFmpeg build and CPU model; it is not a black-box check. `node:test/fixtures/*.flv` are reusable inputs.
- F3 Node-only externals: metrics `engine_event_loop_active_seconds_total`, `engine_event_loop_idle_seconds_total` and `engine_memory_bytes` types `heap_used`, `heap_total`, `external`, `array_buffers`. Both load tools (`node:tools/loadtest/run.mjs`, `node:tools/loadtest/transcode-run.mjs`) and `node:test/metrics-process.test.ts` use them; the P4 saturation rule (requirements R10.1, R10.5) is event loop utilization.
- F4 Transcoding encoder capacity is FFmpeg's and does not depend on the engine language; the engine-side cost per transcoded stream (feeding FFmpeg, demuxing its output, packaging) does.
- F5 Memory per stream (about 55 MB at 6.17 Mbps) is mostly the designed HLS retention.
- F6 Later Node phases changed default behavior of P1–P4 interfaces (metadata protocol v2, P5 default limits and `INDEPENDENT-SEGMENTS`, P6 timestamp handling, P8 part rule), so the reference is the final state, not the phase history.

## 4. Scope of "identical"

- S1 Reference: the Node engine at tag `v0.1.0`. Behavior changes there are avoided during the port; if one is made, the pin moves and the change is ported. Test-harness and load-tool changes that do not change engine behavior are allowed.
- S2 Interfaces covered: everything in `node:README.md` "Integration", `node:docs/media-engine-core_operations.md`, `node:docs/metadata-protocol.md` and the Node requirements §3–§10 and §15, including health endpoints, the metrics listener and Prometheus format, RTMPS/HTTP TLS and secret files, the FFmpeg contract (path, command line, version, direct child process), the object-storage protocols and local directory layout, stdout/stderr usage and the start-up log lines with ports, and the UUID format of `connectionId` / `bootId` — minus the approved differences (§5).
- S3 Oracle: (1) the Node engine documents listed in S2, (2) the black-box tests, (3) the differential comparison (S4). Behavior that only comes from the Node runtime (default HTTP headers and timeouts, outbound `fetch` defaults, TLS defaults, runtime error text) is not required unless a document or test states it. Free-text `error` / `detail` values are exempt.
- S4 Differential comparison for the same RTMP input:
  - Passthrough renditions: init, parts and segments byte-identical.
  - Playlists: text-identical after normalizing `connectionId` and `PROGRAM-DATE-TIME`, compared at defined points (for example the final playlist with `#EXT-X-ENDLIST`).
  - Transcoded renditions: same segment boundaries, timestamps and structure; bytes may differ.
  - JSON outputs (metadata messages, events, recording index, control API, logs): equal after parsing and normalizing identifiers and times; key order is not significant.
  - Any other deviation found in design needs the user's approval.

## 5. Approved differences from C3

- D1 The Node-only metrics in F3 are removed without replacement. Saturation uses the existing `engine_process_cpu_seconds_total`: CPU utilization of the pinned core > 0.8, replacing the ELU rule of R10.1 / R10.5 in both load tools.
- D2 Container image: no Node.js runtime and a different `/app` content (R15.1, `node:test/e2e/container.test.ts:187`); CI uses Rust commands instead of `npm test` (R15.4).
- D3 Black-box test assertions that depend on D1 or D2 are changed accordingly; every other change to a black-box test beyond the start command or image name is listed here first.

## 6. Phases

Each milestone implements the final-state (`v0.1.0`) behavior of the interfaces it covers. C3 holds in full only at M5. In intermediate milestones the config schema is the full Node schema; a config that uses an unimplemented section or key fails at start (exit code 1); non-config triggers of unimplemented features behave as stated per milestone.

- M1 Passthrough origin: RTMP/RTMPS ingest of legacy H.264 + AAC with P5 default limits, P6 timestamp and protocol handling, LL-HLS with the P8 part rule, admission hook, lifecycle events, control API and health, metadata protocol v2, metrics (all final names except D1; feature metrics stay at zero), HTTP TLS. Not yet: hook `transcode` (non-empty) or `record: true` → publish rejected with `closed` reason `rejected`; E-RTMP enhanced packets or non-AAC audio → `protocol_error`; PROXY protocol config → start fails; SIGHUP → logged and ignored. Black-box acceptance: `main`, `metrics-process`, `p2-backend`, `p2-process`, `p2-tls`, `p3-process`, `p5-process` (non-PROXY cases), `e2e/ingest-compat`, `e2e/metadata-builder` V1. Then the §7 comparison; go/no-go by the user based on the report; on no-go the port stops after M1.
- M2 PROXY protocol v1/v2 (P5) and SIGHUP credential reload (P7). Acceptance adds `p7-reload` and the PROXY cases.
- M3 E-RTMP, HEVC/AV1, non-AAC audio, multitrack, ABR and FFmpeg transcoding (P9). Acceptance adds `transcode-process`, `e2e/ertmp-e2e`, `e2e/transcode-e2e`, `e2e/metadata-builder` V7; R5.13 is verified on the Rust engine with the existing transcoding load tool.
- M4 Recording upload and index (P10). Acceptance adds `recording-process`, `e2e/recording-vod`.
- M5 Container image and CI (P11). Acceptance adds `e2e/container`.

## 7. Comparison

Both engines are measured in the same session on the same machine, with the same load-tool version, saturation rule (D1), pinned core and stream specification (P4 report §2). The Node side is `v0.1.0`, re-measured. The Rust engine runs with its default thread configuration under the same one-core pin. The report gives CPU utilization, RSS and viewer lateness p50/p99 at equal stream counts, and capacity with its step size. CPU profiles are optional.

## 8. Verification coverage

Design produces a traceability table that maps every Node requirement and every Node test file (black-box and in-process) to one of: black-box test, differential scenario (S4), Rust test, or "not applicable" with a reason. The user reviews the table.

## 9. Repository

- G1 License Apache-2.0; every crate dependency has a license compatible with it (no AGPL/GPL code copied or linked).
- G2 Deliverables in this repository: the Rust engine, `config.example.json`, the operations and metadata-protocol documents (updated for §5). The example hook server, playlist builder, player, load tools and black-box tests stay in the Node repository (pinned per S1) and are used from there with an engine-command parameter; Node.js is allowed for development and tests only, not at runtime.
- G3 Supported platform: Linux x86_64.
