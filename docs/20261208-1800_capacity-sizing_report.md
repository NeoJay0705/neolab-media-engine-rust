# capacity-sizing — per-stream resources and GCP cost estimate (report)

Status: estimate for decision, 2026-12-08. Not a requirement. Engine commit measured: `12c65fd` (release build).
Related: `docs/operations.md` §6 (memory rule), `docs/20261205-1142_rust-port_M3-transcode_report.md` (earlier load test),
`docs/20261207-2237_engine-review_findings.md` I-1, I-4..I-9, D-6.

## 1. Inputs (from the user)

| Item | Value |
|---|---|
| Source | H.264 1080p30, 6 Mbit/s, GOP 2 s (OBS / PRISM); some sources may be 720p30 |
| Ladder (returned by the admission hook) | 480p and 160p, 30 fps; the source rendition is passed through, not re-encoded |
| Pull | each stream is pulled by 1–2 Shields; viewers are served by the Shield and the CDN |
| Recording | on |
| Profile | GOP 2 s profile (`docs/operations.md` §7): TD 4, `segmentTargetMs` 1000 |
| Cloud | GCP; Southeast Asia or a nearby cheap region; scale out in the smallest unit to avoid idle capacity |

The ladder bitrates are a hook decision, not derived from the source. Assumed here: 480p 1.2 Mbit/s, 160p 0.3 Mbit/s.
The engine skips ladder entries whose height is not below the source height (`src/transcode/plan.rs`).

## 2. Measurement on the development host

Host: AMD Ryzen 7 3700X (Zen 2, 8 cores / 16 threads), RTX 5060 Ti, FFmpeg 6.1.1. Engine, FFmpeg children and the
publishers (`-c copy`) share the host; no pinning. 30 s window after 12 s warm-up. CPU is in cores of one hardware
thread (process `utime + stime`). Samples: 1080p30 6.1 Mbit/s (load-test sample), 720p30 3.7 Mbit/s (x264 re-encode of
it, GOP 2 s).

| Case | Streams | FFmpeg CPU per stream | Engine CPU | FFmpeg RSS per stream | Engine RSS | Result |
|---|---|---|---|---|---|---|
| CPU, 1080p source | 1 / 2 | 0.58 / 0.61 | ≤ 0.016 | 100 MB | 34 / 62 MB | ok |
| CPU, 1080p source | 14 | 0.76 (10.6 of 16 threads) | 0.13 | 99 MB | 385 MB | ok |
| CPU, 1080p source | 17 | 0.75 (12.7 of 16 threads) | 0.19 | 99 MB | 476 MB | 4 transcoder sessions failed |
| CPU, 720p source | 1 / 2 | 0.40 / 0.42 | ≤ 0.013 | 83 MB | 25 / 42 MB | ok |
| CPU, 720p source | 20 (`maxEncoders` cap) | 0.42 (10.1 of 16 threads) | 0.17 | 81 MB | 358 MB | ok |
| GPU, 1080p source | 1 / 2 | 0.017 | ≤ 0.013 | 220 MB | 34 / 61 MB | ok; NVENC 1–3 %, NVDEC 1–2 %, GPU memory about 220 MB per stream |
| GPU, 720p source | 1 / 2 | 0.017 | ≤ 0.010 | 206 MB | 25 / 43 MB | ok; GPU memory about 180 MB per stream |

Reading:

- CPU path: the cost per stream rises under load (0.6 → 0.76 thread) because SMT threads share a core. The host
  failed at 17 streams (1080p source), so its limit is about 15–16 streams on 8 cores: about 0.5 physical core per
  stream at the limit, 0.6 with 20 % headroom. 720p source: about 0.65 of that.
- GPU path: decode, scale and encode run on the GPU; host CPU per stream is negligible. Host memory per FFmpeg is
  about 210–220 MB (CUDA context), twice the CPU path. On a GPU VM host memory becomes the first limit.
- The earlier ladder test (720/480/360, 1080p30) predicted NVENC use with the NVIDIA table to within 0.3 percentage
  points of the measured value; the GPU estimates below use the same method.
- No latency was measured in these runs; capacity uses the failure point. The M3 load test (same host) kept
  p95 ≤ 173 ms below capacity.

## 3. Per-stream model

| Resource | CPU transcoding | GPU transcoding |
|---|---|---|
| CPU | 1080p source: 0.6 physical core (1.2 SMT vCPU); 720p: 0.4 core (0.8 SMT vCPU) | about 0.03 vCPU (FFmpeg + engine) |
| Host memory | engine about 30 MB + FFmpeg about 100 MB | engine about 30 MB + FFmpeg about 220 MB |
| GPU | — | encode about 6.6 1080p-equivalent frames/s, decode 30 frames/s, GPU memory about 220 MB |
| Ingress | source bitrate (6.1 or 3.7 Mbit/s) | same |
| Engine egress | (Shields pulling + 1 for recording) × output bitrate; output about 7.9 Mbit/s (1080p source) or 5.5 Mbit/s (720p) | same |

Per-node rules that follow:

- Leave about 1–2 GB of host memory for the OS, the engine base and recording buffers
  (`recording.maxBufferBytes`, default 1 GiB; lower it on small VMs).
- Set `rtmp.maxStreams` to the node's stream capacity and `transcode.maxEncoders` to 2 × capacity. Readiness turns
  unready at `maxStreams` (review I-9), so the L4 load balancer health check stops sending new publishes to a full node.

## 4. GCP prices

Source: `github.com/Cyclenerd/google-cloud-pricing-cost-calculator` `pricing.yml`, generated 2026-12-04 from the Cloud
Billing Catalog API; cross-checked with `gcloud-compute.com`. On-demand USD per hour, Linux, no sustained-use discount.
T4 GPU prices were not available from these sources and are not used.

| Machine | vCPU / RAM | asia-southeast1 (Singapore) | asia-east1 (Taiwan) | asia-south1 (Mumbai) | us-central1 (Iowa) |
|---|---|---|---|---|---|
| `t2d-standard-2` (AMD Milan, 1 vCPU = 1 core) | 2 / 8 GB | 0.1042 | 0.0978 | **0.0558** | 0.0845 |
| `t2d-standard-4` | 4 / 16 GB | 0.2085 | 0.1957 | **0.1115** | 0.1690 |
| `c2d-highcpu-2` (Milan, SMT) | 2 / 4 GB | 0.0925 | 0.0868 | 0.0495 | 0.0750 |
| `n2d-highcpu-2` (SMT) | 2 / 2 GB | 0.0770 | 0.0722 | 0.0412 | 0.0624 |
| `g2-standard-4` (1 × L4) | 4 / 16 GB | 0.8720 | 0.8184 | 0.7358 | 0.7068 |
| `g2-standard-8` (1 × L4) | 8 / 32 GB | 1.0531 | 0.9884 | 0.8886 | 0.8536 |

- Taiwan is about 6 % below Singapore. Mumbai is about 46 % below Singapore for the AMD Milan families (T2D, C2D, N2D)
  and about 16 % below for G2. us-central1 is about 19 % below Singapore.
- 1-year committed use costs about 0.63 × on-demand (for example `t2d-standard-2` Singapore 0.066, `g2-standard-4`
  Singapore 0.549).
- Spot VMs can be preempted; a preemption closes every stream on the node. Not used for ingest nodes.

## 5. Node capacity and cost per stream-hour (1080p source, 480p + 160p, Singapore on-demand)

| Node | Limit | Streams per node (planned) | Cost per node-hour | Cost per stream-hour |
|---|---|---|---|---|
| `t2d-standard-2` | CPU: 2 cores / 0.6 | 3 (720p source: 5) | 0.104 | 0.035 (720p: 0.021) |
| `t2d-standard-4` | CPU | 6 (720p: 10) | 0.209 | 0.035 (720p: 0.021) |
| `c2d-highcpu-2` | CPU: 1 core | 1–2 | 0.093 | 0.05–0.09 |
| `g2-standard-4` | host memory: (16 − 2) GB / 0.25 GB | about 50 | 0.872 | 0.017 at full load |
| `g2-standard-8` | L4 decode / encode at 80 % (about 85) | about 85 | 1.053 | 0.012 at full load |

L4 estimate: 2 NVENC (Ada), preset P4 about 470 frames/s each at the reference clock, scaled to the L4 clock → about
790 1080p-equivalent frames/s → about 120 streams at 100 %; 4 NVDEC about 3200 frames/s → about 100 streams.
Accuracy about ± 30 % (clock and small-frame overhead are estimates). `t2d` assumes a Zen 3 core is at least a Zen 2
core of the test host.

Break-even with the smallest unit: one `g2-standard-4` costs as much as 8.4 `t2d-standard-2`, which carry about
25 streams (1080p source) or 42 (720p). Below that concurrent load per region the CPU nodes cost less and scale in
3–5-stream steps; above it a full GPU node costs about half per stream, but it adds capacity in 50-stream steps.

## 6. Costs outside the VM (same order as the VM)

- Recording to Cloud Storage: 3 renditions × one 2 s segment = 1.5 writes/s per stream = 5,400 Class A operations per
  hour, about USD 0.027 per stream-hour at USD 0.005 per 1,000 (list price, not re-checked here). Stored data: about
  3.6 GB per stream-hour (1080p source).
- Engine → Shield traffic: 7.9 Mbit/s = 3.6 GB per stream-hour per Shield. Within one zone over internal IPs it is
  free; across zones in one region about USD 0.01/GB (about 0.036 per stream-hour per Shield); across regions it is
  several times more. Keep engines, Shields and the bucket in one region, ideally one zone per pair.
- RTMP ingress from the internet is free; the L4 load balancer and the CDN are not included.

## 7. Open points

1. T4 (`n1` + T4) price per region; it could be cheaper than L4 per stream when host memory allows.
2. The x264 speed of a `t2d` vCPU and the real L4 capacity: one run each on the target region with the load tool.
3. Mumbai: confirm the Milan discount is a list price in the console and check RTT from the publishers.
4. Image quality NVENC vs x264 at the ladder bitrates (not measured).

## 8. Comparison with Google Live Stream API

Earlier record: `nex-stream` repository, `docs/stream-platform_cdn-selection_comparison.md` §6 and §10 (2026-12-05):
Live Stream API $1.03–1.97 per broadcast hour by region; own GPU transcoding $0.085 per broadcast hour, based on a
design value of 10 ladders per L4 (unmeasured) and a 720p/480p/360p ladder.

Re-checked on 2026-12-08 on `cloud.google.com/livestream/pricing` (on-demand, per channel-hour). The API has no
passthrough, so the 1080p rendition is an HD output; 480p and 160p are SD outputs; input tier HD H.264.

| Region | Input HD | Output HD | Output SD | Channel 1080p + 480p + 160p |
|---|---|---|---|---|
| asia-southeast1 | 0.27 | 0.86 | 0.42 | **1.97** |
| asia-east1 | 0.18 | 0.59 | 0.29 | **1.35** |
| asia-south1 | 0.25 | 0.75 | 0.39 | 1.78 |
| us-central1 | 0.14 | 0.45 | 0.22 | 1.03 |

A channel is billed while active, also without input, with a 10-minute minimum.

| Per stream-hour, Singapore | Transcoding | Ratio to Live Stream API |
|---|---|---|
| Live Stream API | 1.97 | 1 |
| Own, `t2d-standard-2` (3 streams) | 0.035 | about 1/56 |
| Own, `g2-standard-4` full (about 50 streams) | 0.017 | about 1/115 |

Costs both setups share or nearly share are not in the table: segment writes to Cloud Storage (the API also writes
its output to a bucket), storage, delivery. Own setup only: RTMP load balancer data processing (about $0.02 per
stream-hour with the proxy Network Load Balancer, from the same earlier record) and operations staff.

The earlier design value (10 ladders per L4) is about 3 times below the estimate of §5 for that ladder
(720p + 480p + 360p: about 22.6 1080p-equivalent frames/s per stream, about 28 streams per L4 at 80 %). The earlier
$0.085 per broadcast hour is therefore an upper bound.

## 9. Addendum 2026-12-09: review-closeout measurements

Requirements `docs/20261208-2349_review-closeout_requirements.md` R3.1, R3.4, R3.6, R3.10; design
`docs/20261209-0030_review-closeout_design.md` D2, D5–D7. Development host of §2, release build of the review-closeout
branch. Raw files stayed on the host; the figures below are the full result.

**Connections before admission (R3.1).** 500 connections per case, RSS above the engine baseline, per connection:

| Case | Plain RTMP | RTMPS |
|---|---|---|
| Idle after connect | about 62 KB | about 70 KB |
| Holding an incomplete 64 KiB message | about 131 KB | about 130 KB |

A client that raises its chunk size can keep one more unparsed chunk of up to 64 KiB (not measured). Node memory term:
`rtmp.maxConnections` × about 200 KB, about 200 MB at the default 1000 (`docs/operations.md` §6).

**FFmpeg priority on a CPU node (R3.4).** Engine and FFmpeg on 2 CPUs of different physical cores, 3 streams of the
1080p sample, ladder 480p + 160p (`maxEncoders` 6), 15 s warm-up, 60 s hold (450 source parts per run), runs alternated.
Lag = receive time of a `part` metadata message − its nominal end (about −34 ms is normal: a part is emitted one frame
before its nominal end).

| Variant | Source part lag p99 per run (ms) | Median p99 | Rendition 1 / 2 lag p99 (ms) | Transcoder failures | CPU used (engine + FFmpeg) |
|---|---|---|---|---|---|
| A, `ffmpeg` | 3.7, −0.4, 2.5 | 2.47 | 91–97 / 92–96 | 0 | about 1.25 cores |
| B, wrapper `exec nice -n 10 ffmpeg` | 2.5, −1.4, 2.9 | 2.47 | 93–110 / 93–114 | 0 | about 1.27 cores |

No improvement (threshold: 20 % lower p99), so the wrapper is not adopted. The load used about 1.26 of the 2 CPUs; an
overloaded node was not measured. With the wrapper the FFmpeg child still died 0.02 s after `kill -9` of the engine.

**Recording CPU (R3.6).** Passthrough, 20 streams of the 6 Mbit/s sample (15.3 MB/s recorded), engine on 1 CPU, plain
HTTP to a local S3-compatible store (MinIO in Docker on other cores), 4 runs per variant, 0 upload failures and 0 drops.

| Variant | Engine CPU (cores) | RSS at end (MB) |
|---|---|---|
| Recording on | 0.068–0.071 (mean 0.069) | 438–443 |
| Recording off | 0.054–0.061 (mean 0.057) | 433–438 |

Recording adds about 0.012 core at 15.3 MB/s, about 0.0008 core per recorded MB/s, and about 4 MB of RSS (near the run
noise). At 75 MB/s (100 streams of 6 Mbit/s) that is about 0.06 core if linear (not measured). HTTPS to the store would
add TLS CPU.

**RTMPS handshake cost (R3.10).** Engine on 2 CPUs, `rtmps` with `proxyProtocol`, one live passthrough stream; a load
tool sends a PROXY v1 line and one 517-byte ClientHello per connection and closes after the first server flight. The
server negotiated TLS 1.3, X25519, `TLS_AES_256_GCM_SHA384` with both keys. Engine CPU per ClientHello at 100 per second
for 30 s, minus the live-stream baseline:

| Certificate key | CPU per ClientHello | Engine thread saturated at |
|---|---|---|
| RSA-2048 | 0.74 ms | about 1.7 k per second |
| P-256 | 0.22 ms | about 7.4 k per second |

RSA-2048 costs about 3.5 times as much. Stall rate: the source part lag p99 of the live stream never exceeded 500 ms,
even with the engine thread saturated: at most about 250 ms with RSA (offered 8 k per second) and about 50 ms with
P-256 (offered up to 16 k per second, where `rtmp.maxConnections` also rejected connections). One load-tool core sent
about 7 k ClientHellos per second. Failed handshakes produced no log lines at the default `info` level (they are logged at `debug`); only `engine_rtmp_tcp_rejected_total` grew
once `maxConnections` was reached. With more live streams on the node the lag effect is larger (not measured).

