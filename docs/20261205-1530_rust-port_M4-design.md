# rust-port — M4 design addendum (recording upload and index)

Status: ACCEPTED by the main agent under the user's delegation on 2026-12-05 (no requirement conflict or cost item remains). Round 2 applies the read-only review by review-agent-fable (findings F-01–F-10, U-1, U-2), all accepted after checking (§6). The user delegated every choice except requirement conflicts and cost; none remains.
Base: M4 requirements `docs/20261205-1450_rust-port_M4-requirements.md` (CONFIRMED); requirements `docs/20261204-1158_rust-port_requirements.md` §6 M4; design `docs/20261204-1255_rust-port_design.md` (P1–P7, N1–N6, §4 data path); traceability `docs/20261204-1255_rust-port_traceability.md`; M3 addendum `docs/20261205-0030_rust-port_M3-design.md` (DF rules, task format).
`node:` paths are relative to the Node engine repository at tag `v0.1.0`. "P10 Dn" refers to `node:docs/media-engine-core_P10-recording-dvr_design.md`.

## 0. Preconditions

| # | Item | State |
|---|---|---|
| C1 | M3 complete | yes, `2d81707` |
| C2 | M3 acceptance still holds at the M4 start commit (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`) | checked in M4-T1 |
| C3 | `$NODE_ENGINE_DIR/dist` built from `v0.1.0`; the Node test tooling at `rust-port-harness` | checked in M4-T0 and M4-T1 |
| C4 | Docker with `chrislusf/seaweedfs:4.56` (RT `e2e/recording-s3`) | present (requirements F4) |

## 1. Decisions

The user delegated every choice except requirement conflicts and cost; none of the items below is one.

| # | Decision | Reason (first principles) | Alternative (rejected) |
|---|---|---|---|
| M4-D1 | **Dir store writes through `tokio::fs`** (tokio feature `fs`, same crate, no new dependency). The writes run on tokio's blocking pool, which design N3 already allows for DNS. Design N3 gets the dir store as a second user. The signal checks happen at the Node points (`node:src/recording/storage/dir.ts:15-33`): before `mkdir`, after `mkdir`, during the write, before `rename`. The temporary file is completely written and flushed before `rename` (review F-08). On failure the temporary file is removed | Node writes through libuv's thread pool, so the engine thread never waits for the disk. A synchronous write on the engine thread would stall ingest of every stream while a segment is written. The dir store is for development and tests only, so its cost is small either way, but blocking would change timing that the BB tests rely on (live ingest during upload) | Synchronous `std::fs` on the engine thread |
| M4-D2 | **S3 client: a second hyper legacy client** with the hook client's connector (`hyper-rustls`, `webpki-roots`), whose request body is the segment's list of part `Bytes` (a small `hyper::body::Body` over `Vec<Bytes>` with an exact size hint). This is the zero-copy path of design §4. The request (URI and every header, including `Host`) is built by a separate function that the RT cases inspect, because the Node cases mock `fetch` and see no wire (review F-04). The `Host` header is set explicitly to the signed host (`s3Target`). The `Content-Length` header is set explicitly, also when it is 0 (hyper omits it for an empty body; Node `fetch` sends `content-length: 0`, review F-05). Redirects are not followed (`redirect: "manual"`). The response body is always read. SHA-256 (`x-amz-content-sha256`) is computed over the chunks on the engine thread, as Node does | Design §4 already says uploads share the part `Bytes`. `getSegment` in Rust returns the part list (`src/hls/store.rs:483`). The buffer count is the same number as Node's `body.length` (the sum of the parts). Sending the signed `Host` keeps the signature valid for virtual-hosted URLs with upper-case buckets and non-default ports | Concatenating the parts into one `Bytes` (one extra copy per segment) |
| M4-D3 | **`ObjectStore` trait**: `put(key, body, PutOptions { content_type, cache_control, signal: Option<AbortSignal> })` returns a local (non-`Send`) boxed future that resolves to `Result<(), StoreError>`. `StoreError` carries the message and, for HTTP errors, the status (`StoreHttpError`). The recorder runs each attempt with `spawn_local`. It handles the result inside `evloop::run_callback`, so the settle runs as a top-level callback with its microtasks, as a promise continuation does in Node (design P3). `AbortSignal` is the existing one (`src/evloop.rs:382`), extended with an optional reason (`abort_with(reason)`, the rejection carries its text) and `AbortSignal::timeout(ms)` whose rejection is named `TimeoutError`, so the three RT storage cases that read the reason keep their Node expected values (`node:test/recording-storage.test.ts:57,280-283,286-292`, review F-03). Releasing an item only aborts its signal, as Node does; a store that ignores the signal keeps its own attempt task (a test-only case) | One engine thread (N1). The fake stores of the RT recorder tests implement the same trait | — |
| M4-D4 | **Recorder time and timers**: the index tick (`setInterval`), the request timeout, the back-off and the close deadline are `evloop` timers in Node order (design P3). One injectable `now` (default: the engine's `Date.now`) serves both reads, the first-attempt time and the retry-limit check (`node:src/recording/recorder.ts:336,377`). In the RT tests it and the rig's `HlsStore` `now` are bound to the tokio paused clock. The RT helpers `flush` / `advance` translate `vi.advanceTimersByTimeAsync`, which fires each timer at its own time with promise jobs between: `start_paused`, `tokio::time::sleep(ms)` (auto-advance visits each deadline in order, and ready tasks run before the clock moves), then `settle()`. A single `tokio::time::advance` jump is not used, because it fires all due timers at the final time (review F-01). Node's `unref` has no counterpart, as in M3 PD4 | Design P3 | — |
| M4-D5 | **Ownership**: the recorder is `Rc<Recorder>` with `RefCell` state. Items, connections and init records sit in maps keyed by an id that increases with creation, and every iteration is in creation order (never `HashMap` order), as Node's `Set` / `Map` (it fixes the order and `rseq` of the drops at the D11 deadline and the order of index writes, review F-06). Timer and attempt callbacks hold a `Weak<Recorder>` and the item id, never an `Rc` of an item or connection. So a forgotten connection or a finished item frees its memory, and no `Rc` cycle can keep segment `Bytes` alive | Rust has no garbage collector. A cycle (item ↔ connection ↔ init record, the Node object graph) would leak segment bytes for every recorded stream. No Node test can see this | `Rc` links as in the Node object graph |
| M4-D6 | **Index and message JSON** use the JS `JSON.stringify` rules of `jsfmt` (design P2) and Node's key order. `durationSec` is the store's `f64` and `programDateTime` the store's integer milliseconds | The index is compared after parsing (requirements S4), but number text must parse to the same value; `jsfmt` already gives that for the metadata messages | — |
| M4-D7 | **The Docker-dependent RT file (`e2e/recording-s3`) is `#[ignore]`** with the reason "needs Docker". It runs in M4 acceptance with `cargo test --test recording_s3 -- --ignored`. Without Docker it fails with Node's message (`node:test/e2e/recording-s3.test.ts:48-50`), not a skip. One driver test starts one container, runs and reports the five named cases in order, and removes the container also on failure (Node shares one container through `beforeAll` / `afterAll`, review F-09) | Node runs it only in `npm run test:e2e`, never in `npm test` (Docker-free, P10 tasks). `cargo test` stays Docker-free the same way. Where CI runs e2e tests is decided in M5 (R15.4) | Running it in plain `cargo test` (makes Docker a requirement for every developer test run) |

## 2. Scope (module map)

| Rust module | Node source | M4 change |
|---|---|---|
| `recording::storage` (`types`, `dir`, `s3`, `mod` with `create_object_store`) (new) | `recording/storage/*` | Full: `ObjectStore`, `StoreHttpError`, `DirStore` (M4-D1), `S3Store` with `signV4`, `amzDateOf`, `encodeSegment`, `encodeKey`, `s3Target` (M4-D2) |
| `recording::recorder` (new) | `recording/recorder.ts` | Full (P10 D3, D5–D9, D11): `track`, `closed`, `change`, `removed`, `bufferBytes`, `close`; the warnings and their fields as in Node |
| `metadata::messages` | — | `RecordingMessage` already exists (M1); only the "M4: not ported yet" comment changes |
| `config` | `config/index.ts` | Remove the N6 start rejection of `recording.storage` (`src/config.rs:573-574`) |
| `engine` (main) | `main.ts` | The seven `M4:` markers (`src/engine.rs:117,125,148,206,299,428,477`): the recorder is built when `recording.storage` is set (`node:src/main.ts:55-69`); `FanOut` calls the hub, then the recorder, each `guarded`; `recorder.track` in the sink factory before the pipeline exists; `recorder.closed` in the lifecycle `closed`; `recorder.close(shutdown.recordingFlushTimeoutMs)` as the first shutdown step, before the metadata close; the metrics `recording` source (`bufferBytes`, `limitBytes`) |
| `Cargo.toml` | — | tokio feature `fs` (M4-D1). Design §2 updated |
| `evloop` | — | `AbortSignal` reason and `AbortSignal::timeout` (M4-D3) |

Not changed: the hook `record` field and the `record_unsupported` rejection, `hub.recording`, the recording metrics, the config schema and SIGHUP handling (all from M1 / M2, requirements F3).

## 3. Verification

Each item is kept only because removing it leaves a requirement or C3 unverified, or requirements §6 names it.

| Check | Method | Task | Why it cannot be dropped |
|---|---|---|---|
| RT `recording-storage` (20): DirStore, SigV4 against the AWS documented example, `s3Target`, S3Store against a local HTTP server (headers, independent signature recomputation, status, network error, abort, timeout) | RT | T1 | Node expected values for D12 / D13; the AWS example is the only check of the signer against AWS's own numbers |
| RT `e2e/recording-s3` (5) against SeaweedFS in Docker (M4-D7) | RT | T1 | The only proof that the Rust signer interoperates with a SigV4-validating service (P10 V1) |
| RT hook `record` bodies (`node:test/recording-process.test.ts:75-92`: true, false, absent, `"yes"`, `1`, `null`); the cases `tests/hook.rs` lacks are added | RT | T1 | Requirements S3 moved this case from BB to RT; R4.9 fail-closed rule |
| RT `recorder` (20) with the real `HlsStore`, a fake store and faked time | RT | T2 | Node expected values for every P10 rule (V2, V3, V4, D11) |
| RO inside the RT `recorder` rig: after the final index, after a dropped final index and after `close()`: the recorder holds no connection state (M4-T2 keeps connection state by value in id-keyed maps, so a held count of zero replaces the `Weak` check), no item, and no recorder timer is active (the timer count after `store.close()`, because the store arms its own retention timer, `src/hls/store.rs:1275`). Released bytes are already asserted by Node's `bufferBytes() === 0` in the same cases | RO | T2 | M4-D5: leaks of connection state or timers per recorded stream are invisible to every functional test |
| RT `recording-hub` (5) | RT | T2 | Node expected values for P10 D10. `hub.recording` is exercised against live Node in `tests/metadata_node.rs`, but the RT file is required by traceability §1 |
| BB `recording-process`, the 7 engine cases, 3× | BB | T3 | Named by requirements §6 M4; FFmpeg timing |
| BB `e2e/recording-vod`, 3× (FFmpeg CPU transcoding, Chrome) | BB | T3 | Named by requirements §6 M4 |
| DF S6 and S12 with recording (requirements Q2); Node-vs-Node gate first, at 1× and maximum speed | DF | T0 (gate), T4 (Node vs Rust) | Requirements S4 "recording index" |
| End regression with the release binary: `cargo test`, the M1 BB set, DF all scenarios (recording off; S6 and S12 also with recording on) | BB, DF | T4 | T3 changes the shared shutdown path, the store observer and the sink factory |

Not done:
- No SigV4 parity with the live Node module. The AWS example, the independent recomputation and SeaweedFS already fix the signer.
- No capacity measurement with recording (requirements §1).
- No GCS / AWS check (requirements Q3).
- No DF for upload failures: retry and drop outcomes depend on timing. RT `recorder` and BB `recording-process` V5 cover them.

## 4. Risks

- RK1 Timing-dependent BB (FFmpeg publish, transcoding in `recording-vod`): 3× runs; a failure is analysed, not re-run away.
- RK2 Rc cycles or kept timers leak segment bytes: M4-D5 and the RO check in the recorder rig.
- RK3 hyper sends a different `Host` from the signed one: M4-D2 sets it explicitly and builds the request in an inspectable function; the RT case "virtual-hosted style … signs that host" checks the built request. SeaweedFS uses path style on `127.0.0.1`, so it does not check this.

## 5. Proposed tasks (draft; moved to `docs/<date>_rust-port_M4-tasks.md` after the review)

Before M4-T1 (main agent, documents):
- Traceability: §1 note on `recording-process` (7 BB cases, line 75 as RT); §2 M4 RO rows (recorder rig timers / `Weak`) and the end of the `recording.storage` N6 RO row; §3 DF in R5.16–R5.19 and the M4 part of R7.1–R7.8.
- Design §2: tokio feature `fs`; N3: the dir store as a second user of the blocking pool.
- Design §6.3: the recording comparison (requirements Q2).
- The tasks file.

Standing acceptance for every Rust task, as in M1–M3:
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` are clean, including earlier tests.
- RT files keep the Node case names; the report lists each case with its Node line.

Commits: one commit per task after the pre-commit security check. Node-repository tasks commit on `rust-port-harness` (`git diff v0.1.0 -- src` stays empty).

Order: strict chain T1 → T2 → T3 → T4 → T5. T0 (other repository) runs in parallel with T1 and must pass before T4.

| # | Task | Helpers owned | Acceptance (evidence checked by the main agent) |
|---|---|---|---|
| M4-T0 | Node repo: the recording comparison for S6 and S12 (hook key with `record: true`, a `dir` store per engine side in a temporary directory, wait for the `complete` index and all recording messages before the stop, comparisons (a)–(d) and the per-side checks of requirements Q2) | — | Gate Node vs Node identical at 1× and maximum speed (or the scenario changed by a recorded user decision); `git diff v0.1.0 -- src` empty |
| M4-T1 | C2 / C3; `recording::storage` (M4-D1, M4-D2, M4-D3); `AbortSignal` reason and timeout (M4-D3); tokio feature `fs` | — | RT recording-storage (20), RT recording-s3 (5, `--ignored` with Docker), RT hook `record` bodies |
| M4-T2 | `recording::recorder` (M4-D3 – M4-D6) | recorder fake store, `holder`, `flush` / `advance` (M4-D4) (`node:test/recorder.test.ts:10-54`) | RT recorder (20) with the RO assertions; RT recording-hub (5) |
| M4-T3 | N6 `recording.storage` removal (tests `tests/config_m1_rejections.rs:76-123` and `tests/main_start.rs:1,98-129` removed or changed; stale comments `src/config.rs:10,560,570`, `src/engine.rs:8`); engine wiring at the seven markers; metrics source | — | BB recording-process (7 engine cases) 3×; BB e2e/recording-vod 3× |
| M4-T4 | DF Node vs Rust: S6 and S12 with recording; end regression (§3) | — | DF identical; regression clean |
| M4-T5 | Review by review-agent-neon (implementation vs requirements and this addendum), fixes, re-run of the affected acceptance | — | Findings resolved or decided |

## 6. Review round 1 (review-agent-fable, read-only): decisions

| Finding | Decision |
|---|---|
| F-01 fake time: `advanceTimersByTimeAsync` vs one `tokio::time::advance` jump (checked `node:test/recorder.test.ts:284-300`, `tests/metadata_hub.rs:485-488`) | Accepted: M4-D4 (one `now` for both reads; `flush` / `advance` helpers owned by T2) |
| F-02 RO not checkable (store retention timer, `Bytes` has no `Weak`, hanging attempt task; checked `src/hls/store.rs:1270-1278`) | Accepted: RO reworded; M4-D3 release aborts only |
| F-03 three storage cases read the abort reason (checked `node:test/recording-storage.test.ts:51-60,270-292`) | Accepted: `AbortSignal` reason and timeout (M4-D3), so the cases keep their Node values |
| F-04 the virtual-hosted case mocks `fetch` | Accepted: request built in an inspectable function (M4-D2); RK3 corrected |
| F-05 empty body without `Content-Length` | Accepted: header always set (M4-D2) |
| F-06 iteration order | Accepted: M4-D5 |
| F-07 `tests/main_start.rs` and stale comments | Accepted: T3 |
| F-08 flush before `rename` | Accepted: M4-D1 |
| F-09 SeaweedFS container lifetime | Accepted: M4-D7 |
| F-10 factual slips | Accepted: corrected (`main.ts:55-69`, `config_m1_rejections.rs:76-123`, the recording-hub reason, `hyper::body::Body`) |
| U-1 `/metrics` acceptance duplicates the BB case | Accepted: removed from T3 |
| U-2 `Weak` to body `Bytes` | Accepted: removed (covered by `bufferBytes() === 0`) |
