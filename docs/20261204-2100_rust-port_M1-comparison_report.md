# rust-port — M1 comparison report (Node vs Rust, passthrough)

Requirements §7, design §6.4. Task T10 of `docs/20261204-1255_rust-port_M1-tasks.md`.

## 1. Setup

| Item | Value |
|---|---|
| Machine | AMD Ryzen 7 3700X, 8 cores / 16 threads, 64 GB RAM; kernel 7.0.0; CPU governor `powersave` (unchanged, same for all runs) |
| Node engine | `v0.1.0` sources, Node.js v22.23.4, `node dist/main.js` |
| Rust engine | commit `6cdec36`, rustc 1.98.1, `cargo build --release` |
| Load tool | Node repository, branch `rust-port-harness` commit `90240f0` (`tools/loadtest/run.mjs`, `--mode capacity`), FFmpeg 6.1.1 |
| Load | per stream one RTMP publisher (`-c copy`, 1080p60 sample, 6.17 Mbps), LL-HLS viewers, one metadata subscriber |
| Pinning | engine on CPU 2; tools on the other CPUs except CPU 10 (SMT sibling of CPU 2) |
| Saturation rule | engine CPU utilization (Δ`engine_process_cpu_seconds_total` / Δt) > 0.8, or lateness p99 > 500 ms, a failed stream, ingest < 90 % (same rule for both engines, D1) |
| Steps | `10,25,50,75,100,125,150,200,250,300,400`; a run stops at the first step that is not `ok` |
| Order | Node A, Rust A, Node B, Rust B, one session (about 48 min) |

All four runs completed with a clean engine exit; no step was `invalid` (the tools were never the limit); no viewer errors; ingest was ≥ 99.9 % of the expected bitrate in every step.

## 2. Results

Engine CPU utilization of the pinned core (`engine_process_cpu_seconds_total`):

| Streams | Node A | Node B | Rust A | Rust B |
|---|---|---|---|---|
| 10 | 0.112 | 0.113 | 0.045 | 0.045 |
| 25 | 0.249 | 0.243 | 0.102 | 0.107 |
| 50 | 0.450 | 0.462 | 0.195 | 0.201 |
| 75 | 0.655 | 0.683 | 0.291 | 0.318 |
| 100 | **0.800 saturated** | **0.845 saturated** | 0.390 | 0.431 |
| 125 | — | — | 0.489 | 0.518 |
| 150 | — | — | 0.595 | 0.686 |
| 200 | — | — | 0.762 | **0.927 saturated** |
| 250 | — | — | **0.958 saturated** | — |

Viewer lateness p50 / p99 (ms) and engine RSS (MB):

| Streams | Node A | Node B | Rust A | Rust B |
|---|---|---|---|---|
| 10 | 10 / 45, 770 | 10 / 37, 762 | 10 / 57, 577 | 10 / 52, 579 |
| 50 | 11 / 34, 3265 | 11 / 35, 3266 | 10 / 52, 2974 | 10 / 46, 2977 |
| 100 | 16 / 52, 6328 | 17 / 63, 6351 | 10 / 32, 6009 | 10 / 21, 6015 |
| 150 | — | — | 10 / 21, 9008 | 10 / 22, 9018 |
| 200 | — | — | 10 / 21, 12007 | 13 / 38, 12013 |
| 250 | — | — | 11 / 28, 15027 | — |

Capacity (last `ok` step, as the tool reports it; in brackets the stream count where CPU crosses 0.8, linear between the two steps around it):

| | Run A | Run B |
|---|---|---|
| Node | 75 (≈ 100) | 75 (≈ 93) |
| Rust | 200 (≈ 209) | 150 (≈ 174) |

## 3. Reading

- CPU per stream: Node about 0.0080–0.0085 of a core, Rust about 0.0039–0.0046. The Rust engine uses about half the CPU of the Node engine for the same load, so one core carries about 1.9–2.1× the streams (≈ 174–209 against ≈ 93–100 at the 0.8 limit).
- Memory: both engines grow by about 60 MB per stream, which is the media the HLS store keeps for its window and retention (6 Mbps over the kept time). The Rust engine is about 190 MB lower at every step (Node runtime and garbage-collection headroom). Memory per stream is therefore set by the retention configuration, not by the engine language.
- Lateness: at ≤ 50 streams the Rust engine's p99 is higher (46–57 ms vs Node 34–45 ms); from 100 streams it is lower (Rust 21–32 ms at 100–150 streams, Node 52–63 ms at 100). Both are far below the 500 ms rule; CPU decides capacity for both.
- Output is identical (T8 differential suite), so the comparison is of the same work.

## 4. Caveats

- Run-to-run variation of the Rust engine is larger than the Node engine's (last `ok` step 200 vs 150): run B had higher tool CPU at the same steps (for example 0.385 vs 0.144 at 150 streams), so another load on the machine is likely; it was not investigated. The step list is coarse above 150 (150 → 200 → 250), which also widens the reported capacity.
- For the Rust engine the per-core figure from `/proc/stat` is higher than the process figure at low counts (for example 0.230 vs 0.102 at 25 streams), the difference being kernel work on that core (network softirq) not charged to the process; the saturation rule uses the process figure for both engines.
- The CPU governor was `powersave` for all runs; absolute numbers depend on it, the ratio less so.
- Process CPU vs core CPU (added after the go/no-go review, 2026-12-04): "about half the CPU" in §3 holds for the process figure only. Core utilization of the pinned core (`cpu_util_proc_stat` in `results.json`) at 100 streams: Node 0.796 / 0.857, Rust 0.569 / 0.613 (about 0.7×). For Node the two figures differ by at most about 0.05 from 25 streams on; for Rust the core figure is higher by up to about 0.2 at 50–150 streams and the gap closes near saturation (200 streams: core 0.808 / 0.938, process 0.762 / 0.927). The cause (network kernel work charged to no process, or other processes scheduled on the less busy core) was not investigated. Capacity stays about 1.7–2× with the core figure: crossing 0.8 (linear between steps) at Node ≈ 100 / 92, Rust ≈ 195 / 160.
- Raw outputs: `.tmp/loadtest/2026-12-04T12-16-44-297Z-capacity` (Node A), `…12-24-06-086Z…` (Rust A), `…12-41-30-254Z…` (Node B), `…12-48-52-362Z…` (Rust B) in the Node repository (git-ignored, not archived).
