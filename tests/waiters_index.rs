//! R1.6: the held-request registry is indexed per connection. A store change on one connection settles only that
//! connection's ready waiters, in registration order; cancel of a middle waiter and `close()` keep the order.
//!
//! The existing waiter behaviour is covered by `hls_http.rs`, `hls_node.rs` and `p5_output.rs`.

mod helpers;

use std::cell::RefCell;
use std::rc::Rc;

use helpers::hls::*;
use helpers::in_local;
use helpers::media::hls;
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::hls::waiters::{Held, Outcome, Waiters, playlist_check};
use neolab_media_engine::log::create_logger;

/// (connection, registration number, outcome) in settle order.
type Log = Rc<RefCell<Vec<(String, usize, Outcome)>>>;

struct Fx {
    store: HlsStore,
    waiters: Rc<Waiters>,
    log: Log,
    n: usize,
}

impl Fx {
    /// Holds a blocking playlist reload for `msn` (rendition "0") of `conn`; returns its registration number.
    fn hold(&mut self, conn: &str, msn: u64) -> (usize, Held) {
        let n = self.n;
        self.n += 1;
        let log = Rc::clone(&self.log);
        let c = conn.to_string();
        let h = self
            .waiters
            .hold(conn, "0", playlist_check(msn, None), move |o| {
                log.borrow_mut().push((c, n, o))
            });
        (n, h)
    }

    fn settled(&self) -> Vec<(String, usize, Outcome)> {
        std::mem::take(&mut *self.log.borrow_mut())
    }
}

async fn flush() {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

/// init + segment 0 started with its first part: the rendition exists, no segment is complete.
fn start(store: &HlsStore, conn: &str) -> Producer {
    let p = Producer::new(store.output(conn, "stream"));
    p.init(0);
    p.segment_start(0, SegOpts::default());
    p.part(0, 0);
    p
}

fn setup() -> Fx {
    let store = HlsStore::new(StoreOptions {
        hls: hls(),
        logger: Some(create_logger(Some(Rc::new(|_: &str| {})), None, None)),
        mono: None,
    });
    let waiters = Waiters::new(&store, 600_000);
    Fx {
        store,
        waiters,
        log: Rc::default(),
        n: 0,
    }
}

/// R1.6: many waiters on X and a few on Y (interleaved registration); a change on Y settles only Y's ready waiters in
/// registration order; cancel of a middle waiter works; a change on X settles the rest of X in registration order;
/// close() settles what is left in registration order.
#[tokio::test]
async fn change_on_one_connection_settles_only_its_ready_waiters_in_registration_order() {
    in_local(async {
        let mut f = setup();
        let px = start(&f.store, "X");
        let py = start(&f.store, "Y");
        flush().await;
        f.settled();

        // 200 waiters on X (msn 0 ready at the X change, every 10th waits for msn 9) with Y's interleaved.
        let mut x_ready = Vec::new();
        let mut x_late = Vec::new();
        let mut y_ready = Vec::new();
        let mut y_late = Vec::new();
        let mut x_held = Vec::new();
        for i in 0..200 {
            let (n, h) = f.hold("X", if i % 10 == 9 { 9 } else { 0 });
            if i % 10 == 9 {
                x_late.push(n);
            } else {
                x_ready.push(n);
            }
            x_held.push(h);
            if i % 50 == 0 {
                let late = i % 100 == 50;
                let (n, h) = f.hold("Y", if late { 9 } else { 0 });
                if late {
                    y_late.push(n);
                } else {
                    y_ready.push(n);
                }
                std::mem::forget(h); // never cancelled here
            }
        }
        assert_eq!(f.waiters.size(), 204);
        assert_eq!(y_ready.len(), 2);
        assert_eq!(y_late.len(), 2);

        // Y completes segment 0: only Y's msn-0 waiters settle, registration order.
        py.part(0, 1);
        py.segment_end(0, 1.0);
        flush().await;
        let got = f.settled();
        assert_eq!(
            got,
            y_ready
                .iter()
                .map(|n| ("Y".to_string(), *n, Outcome::Ready))
                .collect::<Vec<_>>()
        );
        assert_eq!(f.waiters.size(), 202);

        // Cancel a middle X waiter (a ready one): it never settles; cancel is idempotent.
        let mid = x_ready[x_ready.len() / 2];
        let pos = (0..200)
            .filter(|i| i % 10 != 9)
            .nth(x_ready.len() / 2)
            .unwrap();
        x_held[pos].cancel();
        x_held[pos].cancel();
        assert_eq!(f.waiters.size(), 201);
        assert!(f.settled().is_empty());

        // X completes segment 0: X's remaining ready waiters settle, registration order, without the cancelled one.
        px.part(0, 1);
        px.segment_end(0, 1.0);
        flush().await;
        let got = f.settled();
        let want: Vec<usize> = x_ready.iter().copied().filter(|n| *n != mid).collect();
        assert_eq!(got.iter().map(|g| g.1).collect::<Vec<_>>(), want);
        assert!(got.iter().all(|g| g.0 == "X" && g.2 == Outcome::Ready));
        assert_eq!(f.waiters.size(), x_late.len() + y_late.len());

        // close() settles the rest in registration order.
        f.waiters.close();
        let got = f.settled();
        let mut want_all: Vec<usize> = x_late.iter().chain(&y_late).copied().collect();
        want_all.sort_unstable();
        assert_eq!(got.iter().map(|g| g.1).collect::<Vec<_>>(), want_all);
        assert!(got.iter().all(|g| g.2 == Outcome::Gone));
        assert_eq!(f.waiters.size(), 0);
    })
    .await;
}

/// A waiter finished by an earlier settle of the same pass is skipped (cancelled from another waiter's settle).
#[tokio::test]
async fn a_waiter_cancelled_by_an_earlier_settle_in_the_same_pass_is_not_checked() {
    in_local(async {
        let mut f = setup();
        let px = start(&f.store, "X");
        flush().await;
        let victim: Rc<RefCell<Option<Held>>> = Rc::default();
        let log = Rc::clone(&f.log);
        let v = Rc::clone(&victim);
        let _first = f.waiters.hold("X", "0", playlist_check(0, None), move |o| {
            log.borrow_mut().push(("X".into(), 0, o));
            if let Some(h) = v.borrow().as_ref() {
                h.cancel();
            }
        });
        f.n = 1;
        let (_, h) = f.hold("X", 0);
        *victim.borrow_mut() = Some(h);
        let (last, _h) = f.hold("X", 0);
        px.part(0, 1);
        px.segment_end(0, 1.0);
        flush().await;
        let order: Vec<usize> = f.settled().iter().map(|g| g.1).collect();
        assert_eq!(order, vec![0, last]);
        assert_eq!(f.waiters.size(), 0);
        f.waiters.close();
    })
    .await;
}
