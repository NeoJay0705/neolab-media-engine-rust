//! RO: the event-loop ordering rules of design P3 (`src/evloop.rs`). The expected orders were checked against Node 22
//! (`setTimeout` / `queueMicrotask` / `setImmediate` / `Timeout.refresh()` in one script). Time is tokio's paused clock.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use neolab_media_engine::evloop::{
    AbortSignal, clear_timeout, queue_microtask, refresh_timeout, run_callback, set_immediate,
    set_interval, set_timeout, set_timeout_oneshot,
};
use tokio::task::LocalSet;
use tokio::time::{Instant, sleep};

type Log = Rc<RefCell<Vec<String>>>;

fn log() -> Log {
    Rc::new(RefCell::new(Vec::new()))
}

fn push(l: &Log, s: &str) {
    l.borrow_mut().push(s.to_string());
}

fn snapshot(l: &Log) -> Vec<String> {
    l.borrow().clone()
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Elapsed virtual milliseconds since `t0`.
fn since(t0: Instant) -> u64 {
    Instant::now().duration_since(t0).as_millis() as u64
}

macro_rules! local {
    ($body:expr) => {
        LocalSet::new().run_until($body).await
    };
}

#[tokio::test(start_paused = true)]
async fn same_deadline_timers_fire_in_creation_order() {
    local!(async {
        let l = log();
        for name in ["a", "b", "c", "d"] {
            let l = l.clone();
            set_timeout(10.0, move || push(&l, name));
        }
        sleep(ms(20)).await;
        assert_eq!(snapshot(&l), ["a", "b", "c", "d"]);
    });
}

#[tokio::test(start_paused = true)]
async fn timers_fire_by_deadline_then_creation_order_across_delays() {
    local!(async {
        let l = log();
        // Created in this order; deadlines 30, 10, 20, 10 (the second 10 ms timer after the first).
        for (name, delay) in [("d30", 30.0), ("d10a", 10.0), ("d20", 20.0), ("d10b", 10.0)] {
            let l = l.clone();
            set_timeout(delay, move || push(&l, name));
        }
        sleep(ms(40)).await;
        assert_eq!(snapshot(&l), ["d10a", "d10b", "d20", "d30"]);
    });
}

#[tokio::test(start_paused = true)]
async fn a_microtask_queued_in_a_callback_runs_before_the_next_due_timer() {
    local!(async {
        let l = log();
        let (l1, l2, l3) = (l.clone(), l.clone(), l.clone());
        set_timeout(10.0, move || {
            push(&l1, "t1");
            let l = l1.clone();
            queue_microtask(move || {
                push(&l, "m1");
                // a microtask queued by a microtask runs in the same drain, still before t2
                let l = l.clone();
                queue_microtask(move || push(&l, "m1b"));
            });
            push(&l1, "t1-end");
        });
        set_timeout(10.0, move || push(&l2, "t2"));
        set_timeout(10.0, move || push(&l3, "t3"));
        sleep(ms(20)).await;
        assert_eq!(snapshot(&l), ["t1", "t1-end", "m1", "m1b", "t2", "t3"]);
    });
}

#[tokio::test(start_paused = true)]
async fn set_immediate_runs_after_the_current_callback_and_its_microtasks() {
    local!(async {
        let l = log();
        let (l1, l2) = (l.clone(), l.clone());
        set_timeout(10.0, move || {
            push(&l1, "t1");
            let l = l1.clone();
            set_immediate(move || {
                push(&l, "i1");
                let l2 = l.clone();
                queue_microtask(move || push(&l2, "i1-micro"));
                // an immediate queued by an immediate runs in the next pass, after the other immediates
                set_immediate(move || push(&l, "i1-next"));
            });
            let l = l1.clone();
            set_immediate(move || push(&l, "i2"));
            let l = l1.clone();
            queue_microtask(move || push(&l, "m1"));
            push(&l1, "t1-end");
        });
        // Same deadline: still part of the same timers pass, so it runs before the immediates (Node: check phase).
        set_timeout(10.0, move || push(&l2, "t2"));
        sleep(ms(20)).await;
        assert_eq!(
            snapshot(&l),
            [
                "t1", "t1-end", "m1", "t2", "i1", "i1-micro", "i2", "i1-next"
            ]
        );
    });
}

#[tokio::test(start_paused = true)]
async fn clear_timeout_inside_a_callback_cancels_a_same_deadline_later_timer() {
    local!(async {
        let l = log();
        let victim = Rc::new(RefCell::new(None));
        let (l1, l2, l3) = (l.clone(), l.clone(), l.clone());
        let v = victim.clone();
        set_timeout(20.0, move || push(&l1, "a"));
        set_timeout(20.0, move || {
            push(&l2, "b");
            clear_timeout(v.borrow().unwrap());
        });
        *victim.borrow_mut() = Some(set_timeout(20.0, move || push(&l3, "c")));
        sleep(ms(40)).await;
        assert_eq!(snapshot(&l), ["a", "b"]);
    });
}

#[tokio::test(start_paused = true)]
async fn set_interval_re_arms_and_stops_when_cleared_in_its_own_callback() {
    local!(async {
        let t0 = Instant::now();
        let times: Rc<RefCell<Vec<u64>>> = Rc::new(RefCell::new(Vec::new()));
        let id = Rc::new(RefCell::new(None));
        let (t, i) = (times.clone(), id.clone());
        *id.borrow_mut() = Some(set_interval(10.0, move || {
            t.borrow_mut().push(since(t0));
            if t.borrow().len() == 3 {
                clear_timeout(i.borrow().unwrap());
            }
        }));
        sleep(ms(100)).await;
        assert_eq!(*times.borrow(), [10, 20, 30]);
    });
}

#[tokio::test(start_paused = true)]
async fn interval_and_timeouts_of_the_same_deadline_keep_creation_order_each_round() {
    local!(async {
        let l = log();
        let (l1, l2) = (l.clone(), l.clone());
        let id = Rc::new(RefCell::new(None));
        let (i, n) = (id.clone(), Rc::new(RefCell::new(0)));
        // Round 1 (10 ms): interval, then timeout (created later). Round 2 (20 ms): the timeout created at 10 ms by the
        // interval callback was created before the interval was re-armed, so it comes first.
        *id.borrow_mut() = Some(set_interval(10.0, move || {
            *n.borrow_mut() += 1;
            push(&l1, &format!("iv{}", n.borrow()));
            if *n.borrow() == 1 {
                let l = l1.clone();
                set_timeout(10.0, move || push(&l, "from-iv1"));
            }
            if *n.borrow() == 2 {
                clear_timeout(i.borrow().unwrap());
            }
        }));
        set_timeout(10.0, move || push(&l2, "t"));
        sleep(ms(50)).await;
        assert_eq!(snapshot(&l), ["iv1", "t", "from-iv1", "iv2"]);
    });
}

#[tokio::test(start_paused = true)]
async fn delays_are_clamped_like_node_and_fractions_truncated() {
    local!(async {
        let t0 = Instant::now();
        let fired: Rc<RefCell<Vec<(String, u64)>>> = Rc::new(RefCell::new(Vec::new()));
        let add = |name: &'static str, delay: f64| {
            let f = fired.clone();
            set_timeout(delay, move || f.borrow_mut().push((name.into(), since(t0))));
        };
        add("zero", 0.0);
        add("negative", -5.0);
        add("nan", f64::NAN);
        add("infinity", f64::INFINITY);
        add("above max", 2_147_483_648.0);
        add("half", 0.5);
        add("1.9", 1.9);
        add("2.9", 2.9);
        add("max", 2_147_483_647.0);
        sleep(ms(5)).await;
        let got = fired.borrow().clone();
        let at = |n: &str| got.iter().find(|(k, _)| k == n).map(|(_, t)| *t);
        for n in [
            "zero",
            "negative",
            "nan",
            "infinity",
            "above max",
            "half",
            "1.9",
        ] {
            assert_eq!(at(n), Some(1), "{n}");
        }
        assert_eq!(at("2.9"), Some(2));
        assert_eq!(at("max"), None);
        sleep(ms(2_147_483_647)).await;
        assert_eq!(
            fired.borrow().last().unwrap(),
            &("max".to_string(), 2_147_483_647)
        );
    });
}

#[tokio::test(start_paused = true)]
async fn a_timer_created_in_a_callback_never_fires_in_the_same_pass() {
    local!(async {
        let t0 = Instant::now();
        let times: Rc<RefCell<Vec<(&'static str, u64)>>> = Rc::new(RefCell::new(Vec::new()));
        let (a, b) = (times.clone(), times.clone());
        set_timeout(10.0, move || {
            a.borrow_mut().push(("outer", since(t0)));
            let a = a.clone();
            set_timeout(0.0, move || a.borrow_mut().push(("inner", since(t0))));
        });
        set_timeout(10.0, move || b.borrow_mut().push(("second", since(t0))));
        sleep(ms(30)).await;
        assert_eq!(
            *times.borrow(),
            [("outer", 10), ("second", 10), ("inner", 11)]
        );
    });
}

#[tokio::test(start_paused = true)]
async fn refresh_restarts_a_pending_timer_and_re_arms_one_that_fired() {
    local!(async {
        let t0 = Instant::now();
        let times: Rc<RefCell<Vec<u64>>> = Rc::new(RefCell::new(Vec::new()));
        let t = times.clone();
        let id = set_timeout(40.0, move || t.borrow_mut().push(since(t0)));
        sleep(ms(30)).await;
        assert!(refresh_timeout(id)); // pending: 30 + 40
        sleep(ms(45)).await; // 75: fired at 70
        assert_eq!(*times.borrow(), [70]);
        assert!(refresh_timeout(id)); // fired: fires again at 75 + 40
        sleep(ms(50)).await;
        assert_eq!(*times.borrow(), [70, 115]);
        clear_timeout(id);
        assert!(!refresh_timeout(id)); // cleared: nothing happens
        sleep(ms(100)).await;
        assert_eq!(*times.borrow(), [70, 115]);
    });
}

#[tokio::test(start_paused = true)]
async fn a_oneshot_timer_is_forgotten_after_it_fired() {
    local!(async {
        let l = log();
        let l1 = l.clone();
        let id = set_timeout_oneshot(5.0, move || push(&l1, "once"));
        sleep(ms(10)).await;
        assert_eq!(snapshot(&l), ["once"]);
        assert!(!refresh_timeout(id));
        sleep(ms(10)).await;
        assert_eq!(snapshot(&l), ["once"]);
    });
}

#[tokio::test(start_paused = true)]
async fn run_callback_drains_microtasks_before_returning_to_the_caller() {
    local!(async {
        let l = log();
        let l1 = l.clone();
        let r = run_callback(|| {
            push(&l1, "cb");
            let l = l1.clone();
            queue_microtask(move || {
                push(&l, "m1");
                let l = l.clone();
                queue_microtask(move || push(&l, "m2"));
            });
            // a nested callback does not drain: the outermost one does
            let l = l1.clone();
            run_callback(|| {
                let l2 = l.clone();
                queue_microtask(move || push(&l2, "m-nested"));
                push(&l, "nested");
            });
            push(&l1, "cb-end");
            7
        });
        assert_eq!(r, 7);
        assert_eq!(
            snapshot(&l),
            ["cb", "nested", "cb-end", "m1", "m-nested", "m2"]
        );
    });
}

#[tokio::test(start_paused = true)]
async fn a_microtask_queued_outside_a_callback_runs_on_the_next_turn_before_timers() {
    local!(async {
        let l = log();
        let (l1, l2) = (l.clone(), l.clone());
        set_timeout(1.0, move || push(&l1, "timer"));
        queue_microtask(move || push(&l2, "micro"));
        assert!(snapshot(&l).is_empty()); // not run synchronously
        sleep(ms(5)).await;
        assert_eq!(snapshot(&l), ["micro", "timer"]);
    });
}

#[tokio::test(start_paused = true)]
async fn a_new_runtime_on_the_same_thread_starts_with_a_clean_scheduler() {
    let l = log();
    {
        let l1 = l.clone();
        local!(async {
            set_timeout(1_000_000.0, move || push(&l1, "stale"));
            set_immediate(|| {});
        });
    } // LocalSet dropped with a pending timer
    let l2 = l.clone();
    local!(async {
        set_timeout(5.0, move || push(&l2, "fresh"));
        sleep(ms(10)).await;
    });
    assert_eq!(snapshot(&l), ["fresh"]);
}

#[tokio::test(start_paused = true)]
async fn abort_signal_wakes_waiters_and_is_sticky() {
    local!(async {
        let s = AbortSignal::new();
        assert!(!s.is_aborted());
        let s2 = s.clone();
        let waiter = tokio::task::spawn_local(async move { s2.aborted().await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        s.abort();
        waiter.await.unwrap();
        assert!(s.is_aborted());
        s.aborted().await; // already aborted: completes at once
    });
}

#[tokio::test(start_paused = true)]
async fn abort_signal_reason_abort_with_and_timeout() {
    local!(async {
        // abort(): the AbortError DOMException; the first abort fixes the reason
        let s = AbortSignal::new();
        assert_eq!(s.reason(), None);
        assert_eq!(s.throw_if_aborted(), Ok(()));
        s.abort();
        s.abort_with("later");
        let r = s.reason().unwrap();
        assert_eq!(
            (r.name.as_str(), r.message.as_str()),
            ("AbortError", "This operation was aborted")
        );
        assert_eq!(s.throw_if_aborted(), Err(r));
        // abort(new Error("stop"))
        let s = AbortSignal::new();
        s.abort_with("stop");
        let r = s.reason().unwrap();
        assert_eq!((r.name.as_str(), r.message.as_str()), ("Error", "stop"));
        // AbortSignal.timeout(ms): TimeoutError after ms
        let t = AbortSignal::timeout(150);
        sleep(ms(149)).await;
        assert!(!t.is_aborted());
        t.aborted().await;
        let r = t.reason().unwrap();
        assert_eq!(r.name, "TimeoutError");
        assert_eq!(r.message, "The operation was aborted due to timeout");
        // an explicit abort before the timeout keeps its reason
        let t = AbortSignal::timeout(50);
        t.abort_with("x");
        sleep(ms(100)).await;
        assert_eq!(t.reason().unwrap().name, "Error");
        // a dropped timeout signal leaves no timer task behind (the clock may jump past it without effect)
        drop(AbortSignal::timeout(10));
        sleep(ms(20)).await;
    });
}
