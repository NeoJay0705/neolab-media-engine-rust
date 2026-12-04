//! Port of `node:src/hls/waiters.ts`: the held-request registry (design §6.3). Spec: draft-pantos-hls-rfc8216bis-22
//! §6.2.5.2 (Blocking Playlist Reload) and §6.2.6 (Preload Hints). Requests are held per rendition (P9 D12). A removed
//! rendition is ended: its playlist requests are answered with the ENDLIST playlist, its part requests are "gone" (R5.3).
//! A part that became a gap part has no media: "gone" (P9 D13).
//!
//! P3: the hold timeout is `evloop::set_timeout_oneshot` (`setTimeout`).

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use super::store::{HlsStore, RenditionState};
use crate::evloop::{self, TimerId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Wait,
    Ready,
    Gone,
}

pub type Check = Rc<dyn Fn(Option<&RenditionState>) -> Verdict>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ready,
    Gone,
    Timeout,
}

/// Blocking playlist reload (§6.2.5.2). _HLS_msn alone: the playlist must contain a Media Segment with a Media Sequence
/// Number of M or later (complete here, since a Media Segment has an EXTINF only when complete). With _HLS_part N: the
/// playlist must contain the Partial Segment (M, N) or a later one in (msn, index) order. A request for a Part Index
/// beyond the final part of segment M is therefore "Part 0 of the following Parent Segment" ("the Server MUST treat
/// the request as one for Part Index 0 of the following Parent Segment"). With EXT-X-ENDLIST the directives are ignored.
pub fn playlist_check(msn: u64, part: Option<u64>) -> Check {
    Rc::new(move |s| {
        let Some(s) = s else {
            return Verdict::Gone;
        };
        if s.ended() {
            return Verdict::Ready;
        }
        let Some(part) = part else {
            return if s.last_complete_msn() >= msn as i64 {
                Verdict::Ready
            } else {
                Verdict::Wait
            };
        };
        match s.last_part() {
            Some((lm, li)) if lm > msn || (lm == msn && u64::from(li) >= part) => Verdict::Ready,
            _ => Verdict::Wait,
        }
    })
}

/// A request for a part that is the current preload hint waits until produced; any other missing part (and a gap part) is "gone".
pub fn part_check(msn: u64, index: u32) -> Check {
    Rc::new(move |s| {
        let Some(s) = s else {
            return Verdict::Gone;
        };
        if s.get_part(msn, index).is_some() {
            return Verdict::Ready;
        }
        match s.hint() {
            Some(h) if !s.ended() && h.msn == msn && h.index == index => Verdict::Wait,
            _ => Verdict::Gone,
        }
    })
}

struct Waiter {
    id: u64,
    connection_id: String,
    rendition: String,
    check: Check,
    settle: Box<dyn FnOnce(Outcome)>,
    timer: TimerId,
}

/// Cancels a held request (`Held.cancel`).
pub struct Held {
    cancel: Box<dyn Fn()>,
}

impl Held {
    pub fn cancel(&self) {
        (self.cancel)();
    }
}

pub struct Waiters {
    store: HlsStore,
    hold_timeout_ms: u64,
    held: RefCell<Vec<Waiter>>,
    next_id: Cell<u64>,
    unsubscribe: Box<dyn Fn()>,
}

impl Waiters {
    pub fn new(store: &HlsStore, hold_timeout_ms: u64) -> Rc<Waiters> {
        Rc::new_cyclic(|w: &Weak<Waiters>| {
            let w = w.clone();
            let unsubscribe = store.subscribe(move |id| {
                if let Some(me) = w.upgrade() {
                    me.evaluate(id);
                }
            });
            Waiters {
                store: store.clone(),
                hold_timeout_ms,
                held: RefCell::new(Vec::new()),
                next_id: Cell::new(0),
                unsubscribe,
            }
        })
    }

    /// Number of requests currently held.
    pub fn size(&self) -> usize {
        self.held.borrow().len()
    }

    /// Holds a request until `check` stops saying "wait", the hold timeout fires or `cancel()` is called.
    pub fn hold(
        self: &Rc<Self>,
        connection_id: &str,
        rendition: &str,
        check: Check,
        settle: impl FnOnce(Outcome) + 'static,
    ) -> Held {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let w = Rc::downgrade(self);
        let timer = evloop::set_timeout_oneshot(self.hold_timeout_ms as f64, move || {
            if let Some(me) = w.upgrade() {
                me.finish(id, Outcome::Timeout);
            }
        });
        self.held.borrow_mut().push(Waiter {
            id,
            connection_id: connection_id.to_string(),
            rendition: rendition.to_string(),
            check,
            settle: Box::new(settle),
            timer,
        });
        let w = Rc::downgrade(self);
        Held {
            cancel: Box::new(move || {
                let Some(me) = w.upgrade() else {
                    return;
                };
                let removed = {
                    let mut h = me.held.borrow_mut();
                    h.iter().position(|x| x.id == id).map(|p| h.remove(p))
                };
                if let Some(wt) = removed {
                    evloop::clear_timeout(wt.timer);
                }
            }),
        }
    }

    /// Releases everything (shutdown).
    pub fn close(&self) {
        (self.unsubscribe)();
        let ids: Vec<u64> = self.held.borrow().iter().map(|w| w.id).collect();
        for id in ids {
            self.finish(id, Outcome::Gone);
        }
    }

    fn evaluate(&self, connection_id: &str) {
        // `[...this.held]`: the waiters held now; each is checked (and finished) in registration order.
        let snapshot: Vec<(u64, String, Check)> = self
            .held
            .borrow()
            .iter()
            .filter(|w| w.connection_id == connection_id)
            .map(|w| (w.id, w.rendition.clone(), Rc::clone(&w.check)))
            .collect();
        for (id, rendition, check) in snapshot {
            // A waiter finished by an earlier settle of this pass is no longer held: not checked (it is gone from the set).
            if !self.held.borrow().iter().any(|w| w.id == id) {
                continue;
            }
            let state = self.store.get_rendition(connection_id, &rendition);
            let v = check(state.as_deref());
            if v != Verdict::Wait {
                self.finish(
                    id,
                    if v == Verdict::Ready {
                        Outcome::Ready
                    } else {
                        Outcome::Gone
                    },
                );
            }
        }
    }

    fn finish(&self, id: u64, o: Outcome) {
        let removed = {
            let mut h = self.held.borrow_mut();
            h.iter().position(|x| x.id == id).map(|p| h.remove(p))
        };
        let Some(w) = removed else {
            return;
        };
        evloop::clear_timeout(w.timer);
        (w.settle)(o);
    }
}
