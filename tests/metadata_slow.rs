//! Translation of `test/metadata-slow.test.ts` of the Node engine (v0.1.0): V5 slow consumers over real TCP, P5 V8 heartbeat
//! around coalescing, V4 lag metrics. 7 `it` cases, 7 Rust tests, no templated title.
//!
//! Deviations (the Rust server and client are not Node's):
//! * `serverRes[i].socket.bytesWritten` counts the bytes handed to the socket including Node's own buffered bytes; the helper
//!   `HubFixture::bytes_written` counts the bytes the kernel accepted. So `kernelAccepted = bytesAtEntry - writableLength`
//!   is `bytes_written` itself, and "bytesWritten stays equal" is "the kernel-accepted bytes stay equal".
//! * `serverRes[0].socket?.destroyed ?? true` (test 3) has no counterpart: the response is `destroyed`; that the client sees
//!   the cut-off (`closed` without a clean end) is asserted as in Node.
//! * `Subscriber::read_some(None)` (`res.read()`) takes up to 128 KiB per call, the ~140 KB the Node client's buffers hold
//!   (measured by running the Node test with logging: a full burst of 5 reads gave ~700 KB); with 64 KiB the slow reader of the
//!   no-progress test made no visible progress for longer than `noProgressTimeoutMs`, with 1 MiB it never backed up.
//! * `setImmediate` is `tokio::task::yield_now`.
//! * The reducer runs in the builder bridge (see `tests/helpers/metadata.rs`).

mod helpers;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use helpers::hls::{Producer, SegOpts};
use helpers::in_local;
use helpers::metadata::{
    HubFixture, HubFixtureOptions, Mode, SubOpts, Subscriber, sleep, start_hub_server, type_of,
    until,
};
use helpers::prom::parse_prom;
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::hls::playlist::render_playlist;
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::metadata::hub::SubscriptionStats;
use neolab_media_engine::metrics::engine::{EngineMetricSources, create_engine_metrics};
use serde_json::json;

const THRESHOLD: u64 = 65536;
const NO_PROGRESS_MS: u64 = 1500;
/// The slow reader trickles 3 KiB every ~10 ms (~300 KB/s) while the feeder produces more than that, so it keeps being backlogged.
const SLOW_READ_BYTES: usize = 3072;
const SLOW_FEED_STEPS: usize = 300;
const KICK_MS: u64 = 700;

fn long() -> String {
    "x".repeat(1484) // v2 adds `"rendition":"0",` (16 bytes) to every message: 1484 keeps them at the v1 size
}

fn live() -> String {
    format!("live-{}", long())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn immediate() {
    tokio::task::yield_now().await;
}

/// Produces parts, hints and segments like the cutter: 4 parts of 0.5 s per 2 s segment.
struct Feeder {
    p: Producer,
    msn: Cell<u64>,
    idx: Cell<u32>,
    ops: Cell<u64>,
}

impl Feeder {
    fn new(out: Rc<dyn PipelineOutput>) -> Feeder {
        let p = Producer::new(out);
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.hint(0, 0);
        Feeder {
            p,
            msn: Cell::new(0),
            idx: Cell::new(0),
            ops: Cell::new(0),
        }
    }
    /// One part (+ hint, or segment end/start).
    fn step(&self) {
        self.p.part(self.msn.get(), self.idx.get());
        self.ops.set(self.ops.get() + 1);
        if self.idx.get() < 3 {
            self.idx.set(self.idx.get() + 1);
            self.p.hint(self.msn.get(), self.idx.get());
        } else {
            self.p.segment_end(self.msn.get(), 2.0);
            self.msn.set(self.msn.get() + 1);
            self.idx.set(0);
            self.p.segment_start(self.msn.get(), SegOpts::default());
            self.p.hint(self.msn.get(), 0);
        }
    }
    fn steps(&self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }
}

fn sum(f: &HubFixture) -> SubscriptionStats {
    f.hub.stats().remove(0)
}

fn stats_of(f: &HubFixture, i: usize) -> SubscriptionStats {
    f.hub.stats().remove(i)
}

/// Feeds until the (single) subscription entered coalescing.
async fn feed_until_coalescing(f: &HubFixture, feeder: &Feeder) {
    while !sum(f).coalescing {
        assert!(
            feeder.ops.get() <= 200000,
            "no backpressure after {} steps",
            feeder.ops.get()
        );
        feeder.steps(10);
        immediate().await;
    }
}

/// Keeps feeding until every subscription is coalescing and neither its buffered length nor the bytes handed to the socket
/// changed for `stableMs`.
async fn plateau(f: &HubFixture, feeder: &Feeder, stable_ms: u64) {
    let key = || {
        let a: Vec<String> = f
            .hub
            .stats()
            .iter()
            .map(|s| format!("{}:{}", s.coalescing, s.writable_length))
            .collect();
        let b: Vec<String> = (0..f.server_res.borrow().len())
            .map(|i| f.bytes_written(i).to_string())
            .collect();
        format!("{}/{}", a.join("|"), b.join(","))
    };
    let deadline = now_ms() + 20000;
    let mut last = String::new();
    let mut since = now_ms();
    while now_ms() - since < stable_ms {
        assert!(now_ms() <= deadline, "no plateau");
        feeder.steps(20);
        sleep(20).await;
        let k = key();
        if k != last || !f.hub.stats().iter().all(|s| s.coalescing) {
            last = k;
            since = now_ms();
        }
    }
}

/// One tick of a slow reader (~300 ms). Without `per_read`: a few reads over ~50 ms (a few hundred KB), then nothing.
/// With `per_read`: a steady trickle of at most `per_read` bytes every ~10 ms. `probe` is called every ~10 ms.
async fn slow_tick(sub: &Subscriber, probe: &dyn Fn(), per_read: Option<usize>) -> usize {
    let mut n = 0;
    if let Some(p) = per_read {
        for _ in 0..30 {
            n += sub.read_some(Some(p));
            sleep(10).await;
            probe();
        }
        return n;
    }
    for _ in 0..5 {
        n += sub.read_some(None);
        sleep(10).await;
        probe();
    }
    for _ in 0..25 {
        sleep(10).await;
        probe();
    }
    n
}

fn engine(f: &HubFixture, cid: &str) -> String {
    render_playlist(&f.store.get(cid).unwrap().primary().view())
}

fn hls4(h: &mut neolab_media_engine::config::HlsConfig) {
    h.max_segment_duration_sec = 4;
    h.window_sec = 12;
}

fn ver(f: &HubFixture, cid: &str) -> Option<u64> {
    f.store.snapshot(cid).map(|s| s.ver)
}

async fn open_s(f: &HubFixture, mode: Mode) -> Subscriber {
    Subscriber::open(
        f,
        &json!({"streamIds": ["live-stream"]}),
        SubOpts::mode(mode),
    )
    .await
}

fn count_type(sub: &Subscriber, cid: &str, t: &str) -> usize {
    sub.of(cid).iter().filter(|m| type_of(m) == t).count()
}

/// `V5: slow consumers (real TCP)` / a non-reading client: queue stops growing; after reading resumes: stream for dirty, closed for ended/removed, equal playlist (test/metadata-slow.test.ts:131)
#[tokio::test]
async fn a_non_reading_client_queue_stops_growing_after_reading_resumes_stream_for_dirty_closed_for_ended_removed_equal_playlist()
 {
    in_local(async {
        let live = live();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            backlog_threshold_bytes: Some(THRESHOLD),
            hls: Some(Box::new(|h| {
                h.max_segment_duration_sec = 4;
                h.window_sec = 12;
                h.retention_ms = 200;
            })),
            ..Default::default()
        })
        .await;
        let feeder = Feeder::new(f.store.output(&live, "live-stream"));
        let out_e = f.store.output("ended-1", "live-stream");
        let out_r = f.store.output("removed-1", "live-stream");
        for out in [&out_e, &out_r] {
            let q = Producer::new(out.clone());
            q.init(0);
            q.segment_start(0, SegOpts::default());
            q.part(0, 0);
        }
        let sub = open_s(&f, Mode::Paused).await;
        until(|| f.server_res.borrow().len() == 1 && sum(&f).known == 3, 3000, "subscription known").await;
        let sres = f.res(0);

        // 1. fill the kernel buffers; observe the moment writableNeedDrain became true
        let mut need_drain_before = false; // writableNeedDrain seen true in an iteration that did not enter coalescing
        let mut max_len = 0usize;
        while !sum(&f).coalescing {
            assert!(feeder.ops.get() <= 200000, "no backpressure");
            feeder.steps(10);
            max_len = max_len.max(sres.writable_length());
            if !sum(&f).coalescing && sres.writable_need_drain() {
                need_drain_before = true;
            }
            immediate().await;
        }
        let ops_at_entry = feeder.ops.get();
        plateau(&f, &feeder, 400).await;
        let at_entry = sum(&f);
        let kernel_accepted = f.bytes_written(0);
        assert!(at_entry.writable_need_drain);
        assert!(at_entry.writable_length as u64 > THRESHOLD);
        // real backpressure: the kernel buffers (send + receive of the loopback connection) took MiBs before the user-space buffer grew
        assert!(kernel_accepted > 512 * 1024, "{kernel_accepted}");

        // 2. while coalescing: connections end / are removed, the stream continues, a new connection appears
        out_e.end();
        out_r.end();
        let fresh = Feeder::new(f.store.output("fresh-1", "live-stream"));
        fresh.steps(6);
        let ops_before = feeder.ops.get();
        let mut len_samples: Vec<usize> = Vec::new();
        for i in 0..300 {
            feeder.steps(10);
            fresh.steps(1);
            len_samples.push(sres.writable_length());
            if i % 20 == 0 {
                immediate().await;
            }
        }
        sleep(350).await; // retention 200 ms: removed-1 and ended-1 are removed from the store
        let mid = sum(&f);
        assert!(f.store.get("removed-1").is_none());
        assert!(mid.coalescing);
        assert_eq!(mid.queued, 0);
        assert_eq!(mid.dirty, 2); // live and fresh; the entries of the removed connections were dropped
        assert_eq!(mid.pending_closed, 2); // ended-1, removed-1
        // the queue stopped growing: the user-space buffer did not move although 3000 more steps (~10 MB) were produced
        assert_eq!(*len_samples.iter().max().unwrap(), at_entry.writable_length);
        assert_eq!(len_samples.iter().collect::<std::collections::BTreeSet<_>>().len(), 1);
        assert!((max_len as u64) < THRESHOLD + 512 * 1024);
        assert_eq!(f.bytes_written(0), kernel_accepted);
        assert_eq!(feeder.ops.get() - ops_before, 3000);
        println!(
            "V5 backpressure: coalescing entered after {ops_at_entry} part steps, stable after {ops_before} with writableNeedDrain={}, writableLength={} (threshold {THRESHOLD}), kernel-accepted={kernel_accepted}, needDrain seen earlier={need_drain_before}; after {} more steps writableLength stayed {:?}, queued={}, dirty={}, pendingClosed={}",
            at_entry.writable_need_drain,
            at_entry.writable_length,
            feeder.ops.get() - ops_before,
            len_samples[0],
            mid.queued,
            mid.dirty,
            mid.pending_closed
        );

        // 3. the client resumes reading
        sub.resume();
        sub.wait_for(|| !sum(&f).coalescing, 15000, "leave coalescing").await;
        let converged = || sub.last_ver(&live) == ver(&f, &live) && sub.last_ver("fresh-1") == ver(&f, "fresh-1");
        sub.wait_for(converged, 15000, "converge").await;
        assert_eq!(sub.error(), None);
        assert_eq!(sub.render(&live, "0"), engine(&f, &live));
        assert_eq!(sub.render("fresh-1", "0"), engine(&f, "fresh-1"));
        // closed exactly once for each connection that closed during the pause, including the removed one
        assert_eq!(count_type(&sub, "ended-1", "closed"), 1);
        assert_eq!(count_type(&sub, "removed-1", "closed"), 1);
        assert_eq!(sub.conn("ended-1")["ended"], json!(true));
        assert_eq!(sub.conn("removed-1")["ended"], json!(true));
        // stream for the dirty connections after the pause (live: re-sent, fresh: first appearance)
        assert!(count_type(&sub, &live, "stream") >= 2);
        assert_eq!(type_of(&sub.of("fresh-1")[0]), "stream");
        // the engine continues: incrementals apply again (ver contiguous, otherwise the reducer would have thrown)
        feeder.steps(12);
        sub.wait_for(|| sub.last_ver(&live) == ver(&f, &live), 5000, "post-resume incrementals").await;
        assert_eq!(sub.error(), None);
        assert_eq!(sub.render(&live, "0"), engine(&f, &live));
        assert_eq!(sum(&f).known, 2); // removed-1 and ended-1 were deleted after their closed was sent
        f.stop().await;
    })
    .await;
}

/// The bookkeeping of the probe of the no-progress test.
struct Probe {
    last: Cell<u64>,
    last_co: Cell<bool>,
    run: Cell<u64>,
    max_run: Cell<u64>,
    co_with_stuck: Cell<u64>,
    co_after_stuck: Cell<u64>,
    last_len: Cell<usize>,
    progress_at: Cell<u64>,
    stuck_destroyed_at: Cell<u64>,
    kicks: Cell<u32>,
}

/// `V5: slow consumers (real TCP)` / a client that never reads is disconnected after noProgressTimeoutMs; a slow reader is not (test/metadata-slow.test.ts:226)
#[tokio::test]
async fn a_client_that_never_reads_is_disconnected_after_no_progress_timeout_ms_a_slow_reader_is_not()
 {
    in_local(async {
        let live = live();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            no_progress_timeout_ms: NO_PROGRESS_MS,
            backlog_threshold_bytes: Some(THRESHOLD),
            hls: Some(Box::new(hls4)),
            ..Default::default()
        })
        .await;
        let feeder = Feeder::new(f.store.output(&live, "live-stream"));
        let stuck = open_s(&f, Mode::Paused).await;
        let slow = open_s(&f, Mode::Manual).await;
        until(|| f.hub.stats().len() == 2, 3000, "two subscriptions").await;

        // stats() lists the subscriptions in opening order: [stuck, slow]; once the stuck one is gone the slow one is the only entry
        let slow_stat = || {
            let all = f.hub.stats();
            assert!(!all.is_empty(), "the slow subscription was disconnected");
            all.into_iter().last().unwrap()
        };

        // fill both until both coalesce; remember when the stuck subscription entered coalescing
        let mut stuck_entered_at = 0;
        while f.hub.stats().iter().filter(|s| s.coalescing).count() < 2 {
            assert!(feeder.ops.get() <= 300000, "no backpressure");
            feeder.steps(10);
            if stuck_entered_at == 0 && stats_of(&f, 0).coalescing {
                stuck_entered_at = now_ms();
            }
            immediate().await;
        }
        if stuck_entered_at == 0 {
            stuck_entered_at = now_ms();
        }
        plateau(&f, &feeder, 400).await;

        // the slow subscription's own coalescing time, sampled every ~10 ms
        let st0 = slow_stat();
        let pr = Probe {
            last: Cell::new(now_ms()),
            last_co: Cell::new(st0.coalescing),
            run: Cell::new(0),
            max_run: Cell::new(0),
            co_with_stuck: Cell::new(0),
            co_after_stuck: Cell::new(0),
            last_len: Cell::new(st0.writable_length),
            progress_at: Cell::new(now_ms()), // the last time the slow subscription's backlog shrank or ended (drain)
            stuck_destroyed_at: Cell::new(0),
            kicks: Cell::new(0),
        };
        let probe = || {
            let now = now_ms();
            let dt = now - pr.last.get();
            let st = slow_stat();
            let co = st.coalescing;
            if st.writable_length < pr.last_len.get() || (pr.last_co.get() && !co) {
                pr.progress_at.set(now);
            }
            pr.last_len.set(st.writable_length);
            if pr.last_co.get() && co {
                pr.run.set(pr.run.get() + dt);
                pr.max_run.set(pr.max_run.get().max(pr.run.get()));
                if pr.stuck_destroyed_at.get() != 0 {
                    pr.co_after_stuck.set(pr.co_after_stuck.get() + dt);
                } else {
                    pr.co_with_stuck.set(pr.co_with_stuck.get() + dt);
                }
            } else if !co {
                pr.run.set(0);
            }
            pr.last.set(now);
            pr.last_co.set(co);
            if pr.stuck_destroyed_at.get() == 0 && f.res(0).destroyed() {
                pr.stuck_destroyed_at.set(now);
            }
        };

        // One ~300 ms tick of the slow reader (see SLOW_READ_BYTES / KICK_MS).
        let tick = || async {
            let mut n = slow_tick(&slow, &probe, Some(SLOW_READ_BYTES)).await;
            if now_ms() - pr.progress_at.get() > KICK_MS {
                pr.kicks.set(pr.kicks.get() + 1);
                n += slow_tick(&slow, &probe, None).await;
            }
            n
        };
        let t0 = now_ms();
        let mut slow_bytes = 0usize;
        // the slow reader reads a bit every ~300 ms and the stream continues
        while now_ms() - t0 < 6000 {
            feeder.steps(SLOW_FEED_STEPS);
            let got = tick().await;
            slow_bytes += got;
            if pr.stuck_destroyed_at.get() != 0 && now_ms() - pr.stuck_destroyed_at.get() > 700 {
                break;
            }
        }
        // the stuck one was cut off after about noProgressTimeoutMs of coalescing (checked every 1 s), the slow one is still connected
        let destroyed_at = pr.stuck_destroyed_at.get();
        let stuck_at = destroyed_at.saturating_sub(stuck_entered_at);
        assert!(destroyed_at > 0);
        assert!(stuck_at >= 1400, "{stuck_at}"); // 1500 ms without progress, minus the polling granularity of stuckEnteredAt
        assert!(destroyed_at - t0 < 4000);
        assert!(f.res(0).destroyed());
        assert!(f.logs_contain(|l| l.contains("\"metadata subscription stalled\"") && l.contains("\"level\":\"warn\"")));
        assert_eq!(f.hub.subscription_count(), 1);
        assert!(!f.res(1).destroyed());
        assert!(!slow.closed());
        assert!(slow_bytes > 0);
        assert!(pr.co_with_stuck.get() > 0);
        // keep the slow reader going (at least 2.5 s, at most 10 s) until its own coalescing time clearly exceeds noProgressTimeoutMs
        let t1 = now_ms();
        while now_ms() - t1 < 2500
            || ((pr.co_with_stuck.get() + pr.co_after_stuck.get()) as f64 <= 1.3 * NO_PROGRESS_MS as f64 && now_ms() - t1 < 10000)
        {
            feeder.steps(SLOW_FEED_STEPS);
            slow_bytes += tick().await;
        }
        // the slow subscription itself was coalescing for longer than noProgressTimeoutMs in total (the stretches are separated
        // by its drain events, each of which is progress), including after the stuck one was gone, and was not disconnected
        let total = pr.co_with_stuck.get() + pr.co_after_stuck.get();
        assert!(total > NO_PROGRESS_MS);
        assert!(pr.co_after_stuck.get() > 0);
        assert_eq!(f.hub.stats().len(), 1);
        assert!(!f.res(1).destroyed());
        assert!(!slow.closed());
        assert_eq!(f.hub.subscription_count(), 1);
        assert_eq!(slow.error(), None);
        println!(
            "V5 no-progress: stuck client cut off {stuck_at} ms after it entered coalescing (timeout {NO_PROGRESS_MS} ms); slow subscriber coalescing total {total} ms ({} ms while the stuck one existed + {} ms after), longest continuous stretch {} ms; read {slow_bytes} bytes ({} full-burst reads); still connected (destroyed={}, closed={})",
            pr.co_with_stuck.get(),
            pr.co_after_stuck.get(),
            pr.max_run.get(),
            pr.kicks.get(),
            f.res(1).destroyed(),
            slow.closed()
        );
        drop(stuck);
        f.stop().await;
    })
    .await;
}

/// `V5: slow consumers (real TCP)` / close(timeoutMs) with a non-reading client resolves within timeoutMs + 1 s and destroys it (test/metadata-slow.test.ts:336)
#[tokio::test]
async fn close_timeout_ms_with_a_non_reading_client_resolves_within_timeout_ms_1_s_and_destroys_it()
{
    in_local(async {
        let live = live();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            backlog_threshold_bytes: Some(THRESHOLD),
            hls: Some(Box::new(hls4)),
            ..Default::default()
        })
        .await;
        let feeder = Feeder::new(f.store.output(&live, "live-stream"));
        let stuck = open_s(&f, Mode::Paused).await;
        until(|| f.hub.stats().len() == 1, 5000, "subscription").await;
        feed_until_coalescing(&f, &feeder).await;
        plateau(&f, &feeder, 400).await;
        let t0 = Instant::now();
        f.hub.close(1200).await;
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(1100), "{took:?}");
        assert!(took < Duration::from_millis(1200 + 1000), "{took:?}");
        assert!(f.res(0).destroyed());
        stuck.resume(); // the cut-off response never ends cleanly: no chunked terminator
        until(|| stuck.closed(), 5000, "client sees the cut-off").await;
        assert!(!stuck.ended());
        assert_eq!(f.hub.subscription_count(), 0);
        assert!(f.logs_contain(|l| l.contains("metadata flush deadline reached")));
        f.stop().await;
    })
    .await;
}

/// `V5: slow consumers (real TCP)` / close() with a healthy client delivers the queued batch and ends the response cleanly (test/metadata-slow.test.ts:359)
#[tokio::test]
async fn close_with_a_healthy_client_delivers_the_queued_batch_and_ends_the_response_cleanly() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            n: 100,
            t: 60000,
            ..Default::default()
        })
        .await; // T so long that only close() can write the batch
        let feeder = Feeder::new(f.store.output("c1", "live-stream"));
        let sub = open_s(&f, Mode::Flow).await;
        sub.wait_for(|| sub.snapshot_ended(), 5000, "snapshot_end")
            .await;
        feeder.steps(3);
        let v = ver(&f, "c1");
        sleep(30).await;
        assert_ne!(sub.last_ver("c1"), v); // still queued
        f.hub.close(2000).await;
        sub.wait_for(|| sub.ended(), 3000, "response end").await;
        assert!(sub.closed() || sub.ended());
        assert_eq!(sub.last_ver("c1"), v);
        assert_eq!(sub.error(), None);
        assert_eq!(sub.render("c1", "0"), engine(&f, "c1"));
        assert_eq!(f.hub.subscription_count(), 0);
        f.stop().await;
    })
    .await;
}

/// `V5: slow consumers (real TCP)` / close() while coalescing finishes dirty/pendingClosed on drain, then ends (test/metadata-slow.test.ts:379)
#[tokio::test]
async fn close_while_coalescing_finishes_dirty_pending_closed_on_drain_then_ends() {
    in_local(async {
        let live = live();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            backlog_threshold_bytes: Some(THRESHOLD),
            hls: Some(Box::new(hls4)),
            ..Default::default()
        })
        .await;
        let feeder = Feeder::new(f.store.output(&live, "live-stream"));
        let out_e = f.store.output("ended-1", "live-stream");
        let q = Producer::new(out_e.clone());
        q.init(0);
        q.segment_start(0, SegOpts::default());
        q.part(0, 0);
        let sub = open_s(&f, Mode::Paused).await;
        until(|| sum(&f).known == 2, 3000, "known").await;
        feed_until_coalescing(&f, &feeder).await;
        plateau(&f, &feeder, 400).await;
        out_e.end();
        feeder.steps(30);
        assert_eq!(sum(&f).pending_closed, 1);
        let resolved = Rc::new(Cell::new(false));
        let closing = {
            let (hub, resolved) = (f.hub.clone(), Rc::clone(&resolved));
            tokio::task::spawn_local(async move {
                hub.close(10000).await;
                resolved.set(true);
            })
        };
        sleep(200).await;
        assert!(!resolved.get()); // waiting for the client
        sub.resume();
        closing.await.unwrap();
        sub.wait_for(|| sub.ended(), 5000, "clean end").await;
        assert_eq!(sub.error(), None);
        assert_eq!(count_type(&sub, "ended-1", "closed"), 1);
        assert_eq!(sub.conn("ended-1")["ended"], json!(true));
        assert_eq!(sub.last_ver(&live), ver(&f, &live));
        assert_eq!(sub.render(&live, "0"), engine(&f, &live));
        f.stop().await;
    })
    .await;
}

/// `P5 V8: heartbeat around coalescing (real TCP)` / no heartbeat is written while coalescing; once the reader catches up and the subscription is idle again, a heartbeat arrives within the interval (test/metadata-slow.test.ts:413)
#[tokio::test]
async fn no_heartbeat_is_written_while_coalescing_once_the_reader_catches_up_and_the_subscription_is_idle_again_a_heartbeat_arrives_within_the_interval()
 {
    in_local(async {
        const INTERVAL: u64 = 300;
        let live = live();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            backlog_threshold_bytes: Some(THRESHOLD),
            heartbeat_interval_ms: INTERVAL,
            hls: Some(Box::new(hls4)),
            ..Default::default()
        })
        .await;
        let feeder = Feeder::new(f.store.output(&live, "live-stream"));
        let sub = open_s(&f, Mode::Paused).await;
        until(|| f.server_res.borrow().len() == 1 && sum(&f).known == 1, 3000, "subscription known").await;
        feed_until_coalescing(&f, &feeder).await;
        plateau(&f, &feeder, 400).await;

        // idle for 3 intervals while coalescing (no feeding): nothing is written to the socket
        let written = f.bytes_written(0);
        sleep(3 * INTERVAL + 100).await;
        assert!(sum(&f).coalescing);
        assert_eq!(f.bytes_written(0), written);

        // the reader catches up; the subscription leaves coalescing and becomes idle
        sub.resume();
        sub.wait_for(|| !sum(&f).coalescing, 15000, "leave coalescing").await;
        sub.wait_for(|| sub.last_ver(&live) == ver(&f, &live), 15000, "converge").await;
        assert_eq!(sub.error(), None);
        let before = sub.of_type("heartbeat").len();
        let t0 = Instant::now();
        sub.wait_for(|| sub.of_type("heartbeat").len() > before, INTERVAL + 700, "heartbeat after coalescing").await;
        let gap = t0.elapsed().as_millis();
        assert!(sub.batches().iter().filter(|b| b.iter().any(|m| type_of(m) == "heartbeat")).all(|b| b.len() == 1));
        assert_eq!(sub.error(), None);
        println!("V8 heartbeat after coalescing: first heartbeat {gap} ms after the reader converged (interval {INTERVAL} ms)");
        f.stop().await;
    })
    .await;
}

/// `V4: lag metrics of a slow reader (in-process)` / backlog above the threshold, coalescing 1, queued > 0, pending age > 0 and increasing; after the reader resumes everything returns to 0 (test/metadata-slow.test.ts:448)
#[tokio::test]
async fn backlog_above_the_threshold_coalescing_1_queued_0_pending_age_0_and_increasing_after_the_reader_resumes_everything_returns_to_0()
 {
    in_local(async {
        let live = live();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            backlog_threshold_bytes: Some(THRESHOLD),
            hls: Some(Box::new(hls4)),
            ..Default::default()
        })
        .await;
        let metrics = {
            let hub = f.hub.clone();
            create_engine_metrics(EngineMetricSources {
                connections: Box::new(|| 0.0),
                drain_mode: Box::new(|| DrainMode::None),
                subscriptions: Box::new(move || hub.subscription_metrics()),
                max_streams: None,
                transcode: None,
                recording: None,
            })
        };
        type Scrape = [Option<f64>; 4];
        let scrape = || -> Scrape {
            let p = parse_prom(&metrics.registry.render().unwrap()).unwrap();
            let l = [("subscription", "s1")];
            [
                p.get("engine_metadata_subscription_backlog_bytes", &l),
                p.get("engine_metadata_subscription_queued_messages", &l),
                p.get("engine_metadata_subscription_coalescing", &l),
                p.get("engine_metadata_subscription_pending_age_seconds", &l),
            ]
        };
        const BACKLOG: usize = 0;
        const QUEUED: usize = 1;
        const COALESCING: usize = 2;
        const AGE: usize = 3;
        assert_eq!(scrape(), [None, None, None, None]);

        let feeder = Feeder::new(f.store.output(&live, "live-stream"));
        let sub = open_s(&f, Mode::Paused).await;
        until(|| f.hub.stats().len() == 1, 3000, "subscription").await;
        assert!(
            f.logs_contain(|l| l.contains("\"msg\":\"metadata subscription opened\"")
                && l.contains("\"subscription\":\"s1\"")
                && l.contains("\"remoteAddress\":\"127.0.0.1\"")
                && l.contains("\"filter\":\"streamIds\""))
        );
        let z = scrape();
        assert_eq!(
            (z[COALESCING], z[QUEUED], z[AGE]),
            (Some(0.0), Some(0.0), Some(0.0))
        );

        feed_until_coalescing(&f, &feeder).await;
        plateau(&f, &feeder, 400).await;
        let a = scrape();
        assert!(a[BACKLOG].unwrap() > THRESHOLD as f64);
        assert_eq!(a[COALESCING], Some(1.0));
        assert!(a[QUEUED].unwrap() > 0.0);
        assert!(a[AGE].unwrap() > 0.0);
        sleep(120).await;
        feeder.steps(10);
        let b = scrape();
        assert_eq!(b[COALESCING], Some(1.0));
        assert!(b[AGE].unwrap() > a[AGE].unwrap());
        assert!(b[AGE].unwrap() >= a[AGE].unwrap() + 0.1);

        sub.resume();
        sub.wait_for(|| !sum(&f).coalescing, 15000, "leave coalescing")
            .await;
        sub.wait_for(|| sub.last_ver(&live) == ver(&f, &live), 15000, "converge")
            .await;
        sleep(50).await;
        let z = scrape();
        assert_eq!(
            (z[COALESCING], z[QUEUED], z[AGE]),
            (Some(0.0), Some(0.0), Some(0.0))
        );

        // the series end with the subscription
        sub.destroy();
        until(
            || f.hub.subscription_count() == 0,
            3000,
            "subscription gone",
        )
        .await;
        assert_eq!(scrape(), [None, None, None, None]);
        f.stop().await;
    })
    .await;
}
