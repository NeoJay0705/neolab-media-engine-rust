//! Port of `node:src/transcode/capacity.ts`.
//!
//! Transcoding capacity (P9 design D20). The unit is an encoder: one per transcoded or compatibility video rendition and
//! one for the AAC encoder. The limit is `transcode.maxEncoders` (0 for `encoder: none`), and 0 while the encoder is
//! unusable (D21: a failed probe).
//!
//! Single engine thread: the shared counters are `Cell`s and capacity and leases are shared through `Rc`.

use std::cell::Cell;
use std::rc::Rc;

pub struct TranscodeCapacity {
    max_encoders: usize,
    used: Cell<usize>,
    usable: Cell<bool>,
}

impl TranscodeCapacity {
    pub fn new(max_encoders: usize) -> Rc<TranscodeCapacity> {
        Rc::new(TranscodeCapacity {
            max_encoders,
            used: Cell::new(0),
            usable: Cell::new(true),
        })
    }

    /// The effective limit.
    pub fn limit(&self) -> usize {
        if self.usable.get() {
            self.max_encoders
        } else {
            0
        }
    }

    pub fn in_use(&self) -> usize {
        self.used.get()
    }

    pub fn free(&self) -> usize {
        self.limit().saturating_sub(self.used.get())
    }

    /// D21: false while the encoder probe fails (the effective limit is 0 and nothing new fits; running leases stay).
    pub fn set_usable(&self, usable: bool) {
        self.usable.set(usable);
    }

    pub fn is_usable(&self) -> bool {
        self.usable.get()
    }

    /// Reserves `units` (may be 0); `None` when fewer than `units` are free.
    pub fn lease(self: &Rc<Self>, units: usize) -> Option<TranscodeLease> {
        if units > self.free() {
            return None;
        }
        self.used.set(self.used.get() + units);
        Some(TranscodeLease {
            capacity: Rc::clone(self),
            held: Cell::new(units),
            open: Cell::new(true),
        })
    }

    pub(crate) fn try_grow(&self, n: usize) -> bool {
        if n > self.free() {
            return false;
        }
        self.used.set(self.used.get() + n);
        true
    }

    fn give(&self, n: usize) {
        self.used.set(self.used.get() - n);
    }
}

/// The units one connection holds.
pub struct TranscodeLease {
    capacity: Rc<TranscodeCapacity>,
    held: Cell<usize>,
    open: Cell<bool>,
}

impl TranscodeLease {
    pub fn units(&self) -> usize {
        self.held.get()
    }

    pub fn released(&self) -> bool {
        !self.open.get()
    }

    /// T2: the actual need replaces the reservation. False (nothing changed) when an increase does not fit or the lease is released.
    pub fn resize(&self, units: usize) -> bool {
        if !self.open.get() {
            return false;
        }
        let held = self.held.get();
        if units > held {
            if !self.capacity.try_grow(units - held) {
                return false;
            }
        } else {
            self.capacity.give(held - units);
        }
        self.held.set(units);
        true
    }

    /// A planned rendition was removed (D20): gives `n` units back (the Node default is 1).
    pub fn release_units(&self, n: usize) {
        if !self.open.get() {
            return;
        }
        let k = n.min(self.held.get());
        self.held.set(self.held.get() - k);
        self.capacity.give(k);
    }

    /// Connection close: gives everything back. Idempotent.
    pub fn release(&self) {
        if !self.open.get() {
            return;
        }
        self.open.set(false);
        self.capacity.give(self.held.get());
        self.held.set(0);
    }
}
