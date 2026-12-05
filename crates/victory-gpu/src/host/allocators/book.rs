//! The bookkeeping of the pool of command allocators (`super`), without a
//! device: which allocator a recording takes, when one may be reset, which
//! spare ones go. Nothing here calls D3D12: the allocator type is a
//! parameter, and what is to be done with one (reset it, make one, let one
//! go) is handed back to the caller, who does it outside the pool's lock.
//! (Kept apart from `super` so that the device test beside
//! `tests/allocator_resident.rs` can drive the same bookkeeping with real
//! allocators.)
//!
//! The rule for resetting an allocator (D3D12): no list is open on it, and
//! the card has finished every list recorded on it since its last reset.
//! Here: an allocator is handed out for a new cycle ([`Taken::Reset`]) only
//! once every lease on it since its last reset was given back
//! ([`Book::give`]; a lease is given back only by a closed list, see
//! `super`) and the newest submission any of those lists was in, `after`,
//! is at most `finished` (the newest submission of which all before it
//! have finished too, `crate::host::FINISHED`).

use std::collections::{BTreeMap, VecDeque};

/// A list's claim on an allocator, from its open to its return: moved,
/// never cloned (two lists recording on one allocator at once would be a
/// mixed stream).
pub(crate) struct Lease<A> {
    pub(crate) allocator: A,
    id: u64,
    /// The list is open on it (taken and not closed since).
    recording: bool,
}

impl<A> Lease<A> {
    /// Which allocator of the pool it is (for tests and reports).
    #[allow(dead_code)]
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

/// What [`Book::take`] decided.
pub(crate) enum Taken<A> {
    /// Another recording on an allocator lists recorded on since its last
    /// reset, none of them open now (several recordings on one allocator,
    /// `VICTORY_ALLOCATOR_PACK`): no reset, the list goes on after theirs.
    Continue(Lease<A>),
    /// An allocator every list of which has finished on the card: reset it
    /// before the list is reset onto it.
    Reset(Lease<A>),
    /// None to be had: make one and hand it to [`Book::made`] with this id.
    Make(u64),
}

/// An allocator with lists on it (leased).
struct Out<A> {
    allocator: A,
    /// Leases on it not given back.
    out: u32,
    /// One of them is open on it.
    recording: bool,
    /// Recordings since its last reset.
    recordings: u32,
    /// The newest submission any list given back was in (0: none sent).
    after: u64,
    /// It is in [`Book::filling`].
    filling: bool,
    /// A list on it could not be closed: never used again, let go once all
    /// its leases are back.
    lost: bool,
}

/// An allocator without lists: given back at `since` (milliseconds), its
/// lists' newest submission `after`.
struct Idle<A> {
    id: u64,
    allocator: A,
    after: u64,
    since: u64,
}

/// Since the start.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Allocators made.
    pub(crate) made: u64,
    /// Allocators let go (spare ones trimmed, lost ones).
    pub(crate) released: u64,
    /// Recordings (leases handed out).
    pub(crate) recordings: u64,
    /// Cycles begun: an allocator made or reset.
    pub(crate) cycles: u64,
    /// Allocators lost: a reset or a list's close failed.
    pub(crate) lost: u64,
    /// The largest `after` given back.
    pub(crate) last_after: u64,
}

pub(crate) struct Book<A> {
    out: BTreeMap<u64, Out<A>>,
    /// Allocators out that may take another recording (pack): the newest
    /// last.
    filling: Vec<u64>,
    /// Allocators without lists whose lists may still run, by `after`.
    waiting: VecDeque<Idle<A>>,
    /// Allocators whose lists have all finished: taken from the back (the
    /// warmest), let go from the front (the longest idle).
    ready: VecDeque<Idle<A>>,
    next: u64,
    pub(crate) counts: Counts,
}

impl<A: Clone> Book<A> {
    pub(crate) const fn new() -> Self {
        Book {
            out: BTreeMap::new(),
            filling: Vec::new(),
            waiting: VecDeque::new(),
            ready: VecDeque::new(),
            next: 0,
            counts: Counts {
                made: 0,
                released: 0,
                recordings: 0,
                cycles: 0,
                lost: 0,
                last_after: 0,
            },
        }
    }

    /// Allocators whose lists have all finished (`after <= finished`) are
    /// ready.
    fn settle(&mut self, finished: u64) {
        while self.waiting.front().is_some_and(|w| w.after <= finished) {
            if let Some(w) = self.waiting.pop_front() {
                self.ready.push_back(w);
            }
        }
    }

    /// An allocator for one recording; `finished`: the newest submission of
    /// which all before it have finished; `pack`: recordings an allocator
    /// takes between two resets (1: one).
    pub(crate) fn take(&mut self, finished: u64, pack: u32) -> Taken<A> {
        if pack > 1 {
            while let Some(id) = self.filling.pop() {
                let Some(o) = self.out.get_mut(&id) else {
                    continue;
                };
                o.filling = false;
                if o.recording || o.lost || o.recordings >= pack {
                    continue;
                }
                // Its lists are closed (none is recording), some may still
                // run: the allocator is not reset, the new list's commands
                // follow theirs.
                o.recording = true;
                o.out += 1;
                o.recordings += 1;
                self.counts.recordings += 1;
                return Taken::Continue(Lease { allocator: o.allocator.clone(), id, recording: true });
            }
        }
        self.settle(finished);
        if let Some(idle) = self.ready.pop_back() {
            self.out.insert(
                idle.id,
                Out {
                    allocator: idle.allocator.clone(),
                    out: 1,
                    recording: true,
                    recordings: 1,
                    after: 0,
                    filling: false,
                    lost: false,
                },
            );
            self.counts.recordings += 1;
            self.counts.cycles += 1;
            return Taken::Reset(Lease { allocator: idle.allocator, id: idle.id, recording: true });
        }
        Taken::Make(self.reserve())
    }

    /// An id for an allocator about to be made outside [`Book::take`].
    pub(crate) fn reserve(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The allocator made for [`Taken::Make`]`(id)`: leased.
    pub(crate) fn made(&mut self, id: u64, allocator: A) -> Lease<A> {
        self.out.insert(
            id,
            Out {
                allocator: allocator.clone(),
                out: 1,
                recording: true,
                recordings: 1,
                after: 0,
                filling: false,
                lost: false,
            },
        );
        self.counts.made += 1;
        self.counts.recordings += 1;
        self.counts.cycles += 1;
        Lease { allocator, id, recording: true }
    }

    /// The reset of [`Taken::Reset`]'s allocator failed: it is not the
    /// pool's any more (the caller lets it go behind what runs now).
    pub(crate) fn reset_failed(&mut self, lease: &Lease<A>) {
        self.out.remove(&lease.id);
        self.counts.lost += 1;
        self.counts.released += 1;
    }

    /// The list on `lease` was closed: with `pack` over 1 another list may
    /// record on the allocator now.
    pub(crate) fn closed(&mut self, lease: &mut Lease<A>, pack: u32) {
        if !std::mem::replace(&mut lease.recording, false) {
            return;
        }
        let Some(o) = self.out.get_mut(&lease.id) else {
            return;
        };
        o.recording = false;
        if pack > 1 && !o.lost && !o.filling && o.recordings < pack {
            o.filling = true;
            self.filling.push(lease.id);
        }
    }

    /// `lease` comes back from a closed list; `after`: the newest submission
    /// the list was in since it took the lease (0: none), `now` in
    /// milliseconds. Once every lease on the allocator is back it waits for
    /// the newest of its lists' submissions. Hands back the lease's own
    /// reference (to be let go outside the lock) and an allocator to let go
    /// (a lost one, all its leases back).
    pub(crate) fn give(&mut self, lease: Lease<A>, after: u64, now: u64) -> (A, Option<A>) {
        let Lease { allocator, id, recording } = lease;
        self.counts.last_after = self.counts.last_after.max(after);
        let Some(o) = self.out.get_mut(&id) else {
            return (allocator, None);
        };
        if recording {
            o.recording = false;
        }
        o.out = o.out.saturating_sub(1);
        o.after = o.after.max(after);
        if o.out > 0 {
            return (allocator, None);
        }
        let Some(o) = self.out.remove(&id) else {
            return (allocator, None);
        };
        if o.filling {
            self.filling.retain(|&f| f != id);
        }
        if o.lost {
            self.counts.released += 1;
            return (allocator, Some(o.allocator));
        }
        let at = self.waiting.partition_point(|w| w.after <= o.after);
        self.waiting.insert(at, Idle { id, allocator: o.allocator, after: o.after, since: now });
        (allocator, None)
    }

    /// As [`Book::give`], for a list that could not be closed: the
    /// allocator is never used again.
    pub(crate) fn lost(&mut self, lease: Lease<A>, after: u64, now: u64) -> (A, Option<A>) {
        if let Some(o) = self.out.get_mut(&lease.id)
            && !o.lost
        {
            o.lost = true;
            self.counts.lost += 1;
        }
        self.give(lease, after, now)
    }

    /// The spare allocators to let go: those ready beyond `spare`, idle for
    /// `idle_ms` at least, the longest idle first; `all`: every ready one.
    pub(crate) fn trim(&mut self, finished: u64, now: u64, spare: usize, idle_ms: u64, all: bool) -> Vec<A> {
        self.settle(finished);
        let keep = if all { 0 } else { spare };
        let mut gone = Vec::new();
        while self.ready.len() > keep {
            if !all && self.ready.front().is_some_and(|f| now.saturating_sub(f.since) < idle_ms) {
                break;
            }
            match self.ready.pop_front() {
                Some(idle) => gone.push(idle.allocator),
                None => break,
            }
        }
        self.counts.released += gone.len() as u64;
        gone
    }

    /// Allocators with lists on them now.
    pub(crate) fn leased(&self) -> usize {
        self.out.len()
    }

    /// Allocators without lists now: waiting for their lists' submissions,
    /// and ready.
    pub(crate) fn idle(&self) -> (usize, usize) {
        (self.waiting.len(), self.ready.len())
    }
}
