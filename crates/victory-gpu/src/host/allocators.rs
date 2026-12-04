//! The title's host lists record with command allocators leased from a pool
//! (`VICTORY_ALLOCATOR_POOL=1` or `2`; `0`, the default for now: each host
//! list keeps an allocator of its own for life, as before).
//!
//! What an allocator costs (`tests/allocator_resident.rs`, RX 9070 XT,
//! 2026-12-03): about 14 KB untouched; from its first recording on 1 MB of
//! the PC's memory the card reads, resident (emptying the working set gave
//! back 68 MB of 1,063 MB for 1,000 of them), kept through `Reset`, given back
//! only when the allocator is let go. Gameplay keeps 2,054 to 2,075 host
//! lists alive for some 208 recorded a frame: most of them idle in the pool
//! of lists, parked with our spare lists or held for the bury lag, each with
//! its megabyte. Here a host list of the title holds an allocator only from
//! the moment it is opened for recording until the card has finished every
//! submission it was in; idle, parked and spare host lists hold none.
//!
//! - `1`: the lease goes back at the landing of the list's flight (or when
//!   a submission that was waited for is done), before the bury lag.
//! - `2`: the lease goes back where the list is reset today (`list::recycle`,
//!   after the bury lag): the same moments of `Reset` as without the pool.
//! - `VICTORY_ALLOCATOR_PACK=<n>` (1, off): up to `n` recordings follow one
//!   another on one allocator between two resets (a list closed, the next one
//!   is reset onto the same allocator while the first may still run); the
//!   allocator is reset only once all of them are back and have run.
//! - `VICTORY_ALLOCATOR_SPARE=<n>` (64): allocators idle in the pool beyond
//!   `n` for 5 s are let go (through [`super::retire`]): `Reset` frees nothing.
//!
//! The rule (D3D12): an allocator is reset only while no list is open on it
//! and after the card has finished every list recorded on it since its last
//! reset. Two guards: a lease leaves its list only when the list is closed
//! (or is closed then, [`HostList::lease_back`]), with the number of the
//! newest submission the list was in ([`HostList::mark_sent`], set in
//! `Host::submit` before the lists go to the queue); and the pool hands an
//! allocator out for a reset only once that number is at most
//! `super::FINISHED` (the newest submission of which all before it have
//! finished too, the rule `retire` and the prelude pool use). The pool's
//! lock is a leaf: no D3D12 call and no other lock under it.
//!
//! Our own one-off lists (`Host::new_list`: card steps, uploads, the
//! present's copy, preludes) keep allocators of their own.

mod book;

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_FLAG_NONE, D3D12_COMMAND_LIST_TYPE_DIRECT, ID3D12CommandAllocator, ID3D12Device,
    ID3D12Device4, ID3D12GraphicsCommandList,
};
use windows::core::Interface;

use super::HostList;

/// `VICTORY_ALLOCATOR_POOL`: 0 off, 1 leases back at the landing, 2 leases
/// back at the list's reset after the bury lag. Read once: a list's
/// allocator comes from one place for the whole run.
pub(crate) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_ALLOCATOR_POOL").ok().as_deref().map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    })
}

/// Whether the title's host lists lease their allocators.
pub(crate) fn on() -> bool {
    mode() != 0
}

/// Whether a lease goes back at the landing of its list's flight.
pub(crate) fn at_landing() -> bool {
    mode() == 1
}

/// Recordings an allocator takes between two resets
/// (`VICTORY_ALLOCATOR_PACK`, 1 to 64; 1 by default).
pub(crate) fn pack() -> u32 {
    static PACK: OnceLock<u32> = OnceLock::new();
    *PACK.get_or_init(|| {
        std::env::var("VICTORY_ALLOCATOR_PACK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1u32).clamp(1, 64)
    })
}

/// Allocators kept idle in the pool beyond which those idle for
/// [`SPARE_IDLE_MS`] are let go (`VICTORY_ALLOCATOR_SPARE`, 64).
pub(crate) fn spare() -> usize {
    static SPARE: OnceLock<usize> = OnceLock::new();
    *SPARE.get_or_init(|| std::env::var("VICTORY_ALLOCATOR_SPARE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(64))
}

/// How long a spare allocator is idle before it goes.
const SPARE_IDLE_MS: u64 = 5_000;

/// A lease of the pool's allocator.
pub(crate) type Lease = book::Lease<ID3D12CommandAllocator>;

struct Pool(book::Book<ID3D12CommandAllocator>);

// SAFETY: D3D12 objects are free-threaded; the pool's lock orders who takes
// an allocator, and only the list holding a lease records with it.
unsafe impl Send for Pool {}

static POOL: Mutex<Pool> = Mutex::new(Pool(book::Book::new()));

fn pool() -> std::sync::MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Host lists left out of a submission since the start: they held no
/// allocator (nothing recorded since their last submission ran).
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// A host list holding no allocator was named by a submission: left out
/// (its D3D12 list may sit on an allocator reset since, and the runtime
/// would drop the whole `ExecuteCommandLists`). Not seen if the title resets
/// every list before it submits it again.
pub(crate) fn left_out() {
    if LEFT_OUT.fetch_add(1, Relaxed) == 0 {
        tracing::warn!(
            "a host list holding no command allocator (submitted again without a reset since it ran) was left out of a \
             submission (VICTORY_ALLOCATOR_POOL): it recorded nothing since"
        );
    }
}

/// An allocator for one recording (`finished`: [`super::FINISHED`]).
pub(crate) fn take(device: &ID3D12Device, finished: u64) -> windows::core::Result<Lease> {
    // (The lock is held for the bookkeeping alone: `pool()` is a temporary.)
    let taken = pool().0.take(finished, pack());
    let id = match taken {
        // No reset: the lists on it are closed and none records (pack).
        book::Taken::Continue(lease) => return Ok(lease),
        book::Taken::Reset(lease) => {
            // SAFETY: the rule for resetting an allocator: every lease on it
            // since its last reset was given back by a closed list, and the
            // newest submission any of those lists was in has finished
            // (`after <= finished`, `Book::take`). The lease is this caller's
            // alone: nobody else records with or resets the allocator.
            match unsafe { lease.allocator.Reset() } {
                Ok(()) => return Ok(lease),
                Err(e) => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!(error = %e, "a pooled command allocator did not reset: let go, another made (VICTORY_ALLOCATOR_POOL)")
                    });
                    pool().0.reset_failed(&lease);
                    // That one goes behind what runs now; a new one needs
                    // no reset.
                    super::retire(lease.allocator);
                    pool().0.reserve()
                }
            }
        }
        book::Taken::Make(id) => id,
    };
    // SAFETY: plain object creation.
    let allocator: ID3D12CommandAllocator = unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)? };
    Ok(pool().0.made(id, allocator))
}

/// The list on `lease` was closed: with [`pack`] another list may record
/// with the allocator from now on.
pub(crate) fn closed(lease: &mut Lease) {
    pool().0.closed(lease, pack());
}

/// `lease` comes back from a closed list that was last in submission
/// `after` (0: none since it took the lease).
pub(crate) fn give(lease: Lease, after: u64) {
    let (own, gone) = pool().0.give(lease, after, super::now_ms());
    // (References let go outside the lock.)
    drop(own);
    if let Some(gone) = gone {
        super::retire(gone);
    }
}

/// As [`give`], from a list that could not be closed: its allocator is let
/// go once every lease on it is back.
pub(crate) fn lost(lease: Lease, after: u64) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::warn!("a host list holding a pooled command allocator did not close: the allocator is let go"));
    let (own, gone) = pool().0.lost(lease, after, super::now_ms());
    drop(own);
    if let Some(gone) = gone {
        super::retire(gone);
    }
}

/// Lets the spare allocators go (the sweep, once a second; `all`: every idle
/// one whose lists have run, under the commit floor). Through `retire`:
/// dropped behind what runs now and the bury lag, though their lists have
/// all finished.
pub(crate) fn trim(finished: u64, all: bool) {
    if !on() {
        return;
    }
    let gone = pool().0.trim(finished, super::now_ms(), spare(), SPARE_IDLE_MS, all);
    for allocator in gone {
        super::retire(allocator);
    }
}

/// What the pool holds and did: allocators leased now, waiting for their
/// lists' submissions, ready, and the counts since the start.
pub(crate) struct Counts {
    pub(crate) leased: u64,
    pub(crate) waiting: u64,
    pub(crate) ready: u64,
    pub(crate) since: book::Counts,
}

impl Counts {
    /// Allocators alive (leased and idle).
    pub(crate) fn alive(&self) -> u64 {
        self.leased + self.waiting + self.ready
    }

    /// Recordings per allocator between two resets, on average.
    pub(crate) fn pack_average(&self) -> f64 {
        if self.since.cycles == 0 { 0.0 } else { self.since.recordings as f64 / self.since.cycles as f64 }
    }
}

pub(crate) fn counts() -> Counts {
    let pool = pool();
    let (waiting, ready) = pool.0.idle();
    Counts { leased: pool.0.leased() as u64, waiting: waiting as u64, ready: ready as u64, since: pool.0.counts }
}

/// For the "memory places" line (appended at its end).
pub(crate) fn places_text() -> String {
    let c = counts();
    format!(
        "; command allocators of the title's host lists: leased now {}, idle in the pool now {}, made since the start {}, \
         released since the start {}, recordings per allocator (pack) average {:.2} (VICTORY_ALLOCATOR_POOL={}, \
         VICTORY_ALLOCATOR_PACK={})",
        c.leased,
        c.waiting + c.ready,
        c.since.made,
        c.since.released,
        c.pack_average(),
        mode(),
        pack()
    )
}

/// For the report of a removed device: what the pool held (empty when off).
pub(crate) fn removal_text() -> String {
    if !on() {
        return String::new();
    }
    let c = counts();
    format!(
        "; pooled command allocators (VICTORY_ALLOCATOR_POOL={}, VICTORY_ALLOCATOR_PACK={}): leased {}, waiting for their \
         lists' submissions {}, ready {}, made {}, released {}, lost {}, the newest submission a lease came back after {}, \
         lists left out of submissions {}",
        mode(),
        pack(),
        c.leased,
        c.waiting,
        c.ready,
        c.since.made,
        c.since.released,
        c.since.lost,
        c.since.last_after,
        LEFT_OUT.load(Relaxed)
    )
}

/// The settings, said once.
pub(crate) fn say_settings() {
    tracing::info!(
        "command allocators of the title's host lists (VICTORY_ALLOCATOR_POOL={}, VICTORY_ALLOCATOR_PACK={}, \
         VICTORY_ALLOCATOR_SPARE={}): {}",
        mode(),
        pack(),
        spare(),
        match mode() {
            0 => "each host list keeps an allocator of its own for life, as before".to_string(),
            m => format!(
                "leased from a pool for each recording and given back {}; up to {} recordings on one allocator between two \
                 resets; idle ones beyond {} let go after {} s",
                if m == 1 {
                    "once the card has finished the list's submissions (at the landing)"
                } else {
                    "when the host list is reset (after the bury lag)"
                },
                pack(),
                spare(),
                SPARE_IDLE_MS / 1000
            ),
        }
    );
}

/// A closed D3D12 list on no allocator, for a pooled host list: opened
/// onto a lease when it records ([`HostList::open_parked`]).
pub(super) fn closed_list(device: &ID3D12Device) -> windows::core::Result<ID3D12GraphicsCommandList> {
    if let Ok(device4) = device.cast::<ID3D12Device4>() {
        // SAFETY: plain object creation (a closed list, no allocator).
        return unsafe { device4.CreateCommandList1(0, D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_LIST_FLAG_NONE) };
    }
    // Without `ID3D12Device4`: made on a lease, closed empty, the lease given
    // back (nothing of it was sent).
    let lease = take(device, super::FINISHED.load(Acquire))?;
    // SAFETY: plain object creation on a leased allocator nobody else
    // records with; closed before the lease goes back.
    let made = unsafe {
        (|| -> windows::core::Result<ID3D12GraphicsCommandList> {
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &lease.allocator, None)?;
            list.Close()?;
            Ok(list)
        })()
    };
    match &made {
        Ok(_) => give(lease, 0),
        Err(_) => lost(lease, 0),
    }
    made
}

/// What a host list holds of a command allocator.
pub(super) enum Alloc {
    /// Its own, for life (the pool off, and our own one-off lists).
    Own(ID3D12CommandAllocator),
    /// Leased for each recording.
    Pooled(Pooled),
}

/// A pooled host list holds no allocator: closed, nothing recorded since it
/// was cleared (made, or its last submission ran).
const PARKED: u8 = 0;
/// Open for recording on its lease.
const OPEN: u8 = 1;
/// Closed, holding its lease (sent or not).
const CLOSED: u8 = 2;
/// Its submissions ran and its lease went back at their landing
/// (`VICTORY_ALLOCATOR_POOL=1`); cleared when it is parked.
const SPENT: u8 = 3;

pub(super) struct Pooled {
    lease: Mutex<Option<Lease>>,
    stage: AtomicU8,
    /// The newest submission the list was in since it took its lease (0:
    /// none).
    sent: AtomicU64,
}

impl Pooled {
    pub(super) fn new() -> Pooled {
        Pooled { lease: Mutex::new(None), stage: AtomicU8::new(PARKED), sent: AtomicU64::new(0) }
    }

    fn lease(&self) -> std::sync::MutexGuard<'_, Option<Lease>> {
        self.lease.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Where a lease of a list dropped with it goes back after: its newest
/// submission, and every submission begun or queued now (as `retire`
/// counts them), so that a list dropped while it might still run costs a
/// wait, never a reset under the card.
fn dropped_after(sent: u64, started: u64, queued: u64) -> u64 {
    sent.max(started + queued)
}

impl HostList {
    fn pooled(&self) -> Option<&Pooled> {
        match &self.allocator {
            Alloc::Pooled(p) => Some(p),
            Alloc::Own(_) => None,
        }
    }

    /// A list of the pool holding no allocator (parked, or spent at its
    /// landing): closed, recorded nothing since it ran or was made. It is
    /// not closed, recorded into or sent again before it is opened
    /// ([`HostList::open_parked`], or its reset). Never with the pool off.
    pub(crate) fn parked(&self) -> bool {
        self.pooled().is_some_and(|p| matches!(p.stage.load(Acquire), PARKED | SPENT))
    }

    /// A list of the pool holding a lease.
    pub(crate) fn leased(&self) -> bool {
        self.pooled().is_some_and(|p| p.lease().is_some())
    }

    /// A parked list of the pool opened for recording, as a list taken
    /// from the idle pool was open before; every other list as it is.
    pub(crate) fn open_parked(&self) {
        let Some(p) = self.pooled() else {
            return;
        };
        if p.stage.load(Acquire) != PARKED {
            return;
        }
        if let Err(e) = self.lease_open(p) {
            super::fail(format_args!("a host command list did not reset ({e})"));
        }
        self._alive.opened();
        self.passes_begin();
    }

    /// Takes a lease and resets the (closed) list onto it.
    pub(super) fn lease_open(&self, p: &Pooled) -> windows::core::Result<()> {
        let device = &super::host().ok_or_else(windows::core::Error::empty)?.device;
        let lease = take(device, super::FINISHED.load(Acquire))?;
        // SAFETY: the list is closed (parked, spent, or closed and its
        // lease given back just now); the allocator is this lease's alone
        // to record with (`take`).
        match unsafe { self.list.Reset(&lease.allocator, None) } {
            Ok(()) => {
                p.sent.store(0, Release);
                *p.lease() = Some(lease);
                p.stage.store(OPEN, Release);
                Ok(())
            }
            Err(e) => {
                // (What the failed reset left on the allocator is not
                // known: it is not used again.)
                lost(lease, 0);
                Err(e)
            }
        }
    }

    /// The lease goes back, if the list holds one: the list is closed first
    /// if it is open (the title reset or let go a list it never closed),
    /// since an allocator is reset only while no list is open on it. Its
    /// newest submission comes with it; `at_least`: a later one it waits
    /// for all the same (a list dropped).
    fn lease_back(&self, p: &Pooled, at_least: u64) {
        let Some(lease) = p.lease().take() else {
            return;
        };
        let after = p.sent.swap(0, AcqRel).max(at_least);
        if p.stage.load(Acquire) == OPEN {
            // SAFETY: an open list of ours, recorded by this thread alone.
            let closed = unsafe { self.list.Close() };
            self._alive.closed();
            p.stage.store(CLOSED, Release);
            if closed.is_err() {
                lost(lease, after);
                return;
            }
        }
        give(lease, after);
    }

    /// With the pool: the list was closed (`HostList::close`): another list
    /// may record on its allocator ([`pack`]).
    pub(super) fn pooled_closed(&self) {
        let Some(p) = self.pooled() else {
            return;
        };
        p.stage.store(CLOSED, Release);
        if let Some(lease) = p.lease().as_mut() {
            closed(lease);
        }
    }

    /// The list goes in submission `number` (`Host::submit`, before it goes
    /// to the queue): its lease is not reset before that has finished.
    pub(crate) fn mark_sent(&self, number: u64) {
        if let Some(p) = self.pooled() {
            p.sent.fetch_max(number, AcqRel);
        }
    }

    /// `VICTORY_ALLOCATOR_POOL=1`: the list's flight has landed (the card
    /// ran it: its fence was reached, or the submission was waited for),
    /// and the list waits for the bury lag before it is parked. Its lease
    /// goes back now, with the number of its submission; the closed D3D12
    /// list is never sent again (the next use of the host list is its
    /// [`HostList::park`], which clears it, and its reset, which opens it on
    /// another lease).
    pub(crate) fn spend(&self) {
        let Some(p) = self.pooled() else {
            return;
        };
        if p.lease().is_none() {
            return;
        }
        self.lease_back(p, 0);
        p.stage.store(SPENT, Release);
    }

    /// Instead of [`HostList::reset`] where a list waits to be used again
    /// (the idle pool, a spare list) with the pool on: what it kept for its
    /// commands goes as at a reset, its lease goes back, and it stays closed
    /// holding no allocator until it is opened. Our own lists are reset.
    pub(crate) fn park(&self) {
        let Some(p) = self.pooled() else {
            self.reset();
            return;
        };
        self.clear_ran();
        self.clear_kept();
        // Its submissions have run (it comes from a landing or a waited
        // submission, or was never sent): the lease goes back with the
        // newest of them, and is reset by the pool only once that finished.
        self.lease_back(p, 0);
        p.stage.store(PARKED, Release);
    }

    /// The pooled part of [`HostList::reset`] (its clearing done): the lease
    /// goes back and the list is opened on another (or on the same,
    /// reset, or on the same after the lists before it with [`pack`]).
    /// Legal: the title resets a list only once every submission of it has
    /// run, which the lease's number guards again.
    pub(super) fn pooled_reset(&self, p: &Pooled) -> windows::core::Result<()> {
        self.lease_back(p, 0);
        self.lease_open(p)
    }

    /// From `Drop`: a lease still held goes back behind everything begun or
    /// queued now ([`dropped_after`]); our own allocator is counted gone.
    pub(super) fn drop_allocator(&mut self) {
        match &self.allocator {
            Alloc::Own(_) => {
                super::OWN_ALLOCATOR_LISTS.fetch_sub(1, Relaxed);
            }
            Alloc::Pooled(p) => {
                if p.lease().is_some() {
                    let (started, _) = super::submissions();
                    let at_least = dropped_after(0, started, crate::queue::queued());
                    self.lease_back(p, at_least);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::dropped_after;

    /// A list dropped without being sent waits for every submission begun
    /// or queued; one sent later than that waits for its own.
    #[test]
    fn a_dropped_list_waits_for_what_may_run() {
        assert_eq!(dropped_after(0, 40, 3), 43);
        assert_eq!(dropped_after(50, 40, 3), 50);
    }
}

#[cfg(test)]
mod book_tests {
    use super::book::{Book, Lease, Taken};

    /// An allocator for the tests: its number.
    type A = u32;

    fn lease(book: &mut Book<A>, finished: u64, pack: u32) -> (Lease<A>, &'static str) {
        match book.take(finished, pack) {
            Taken::Continue(l) => (l, "continue"),
            Taken::Reset(l) => (l, "reset"),
            Taken::Make(id) => (book.made(id, id as A), "make"),
        }
    }

    /// A lease given back after submission 5 is not handed out again (not
    /// reset) before submission 5 has finished.
    #[test]
    fn a_lease_is_not_taken_again_before_its_submission_finished() {
        let mut book = Book::new();
        let (mut a, how) = lease(&mut book, 0, 1);
        assert_eq!(how, "make");
        book.closed(&mut a, 1);
        let id = a.id();
        let _ = book.give(a, 5, 0);
        assert_eq!(book.idle(), (1, 0));
        let (b, how) = lease(&mut book, 4, 1);
        assert_eq!(how, "make", "submission 5 has not finished");
        assert_ne!(b.id(), id);
        let (c, how) = lease(&mut book, 5, 1);
        assert_eq!((how, c.id()), ("reset", id));
        assert_eq!(book.leased(), 2);
    }

    /// A list closed and dropped without being sent gives its lease back
    /// with 0: it is ready at once.
    #[test]
    fn a_dropped_unsent_list_gives_its_lease_back() {
        let mut book = Book::new();
        let (mut a, _) = lease(&mut book, 0, 1);
        let id = a.id();
        book.closed(&mut a, 1);
        let _ = book.give(a, 0, 0);
        let (b, how) = lease(&mut book, 0, 1);
        assert_eq!((how, b.id()), ("reset", id));
        assert_eq!(book.counts.made, 1);
    }

    /// Leases given back out of order: the allocator of the later
    /// submission waits, the earlier one is ready.
    #[test]
    fn allocators_wait_by_their_newest_submission() {
        let mut book = Book::new();
        let (a, _) = lease(&mut book, 0, 1);
        let (b, _) = lease(&mut book, 0, 1);
        let (ia, ib) = (a.id(), b.id());
        let _ = book.give(a, 9, 0);
        let _ = book.give(b, 3, 0);
        let (c, how) = lease(&mut book, 3, 1);
        assert_eq!((how, c.id()), ("reset", ib));
        let (d, how) = lease(&mut book, 8, 1);
        assert_eq!(how, "make");
        let (e, how) = lease(&mut book, 9, 1);
        assert_eq!((how, e.id()), ("reset", ia));
        let _ = (d, e);
    }

    /// Spare ones go only beyond the bound and after the idle time, the
    /// longest idle first; under the commit floor all of them.
    #[test]
    fn spare_allocators_are_let_go() {
        let mut book = Book::new();
        let leases: Vec<_> = (0..10).map(|_| lease(&mut book, 0, 1).0).collect();
        for (i, l) in leases.into_iter().enumerate() {
            let _ = book.give(l, 0, i as u64);
        }
        assert!(book.trim(0, 1_000, 4, 5_000, false).is_empty(), "not idle long enough");
        let gone = book.trim(0, 5_003, 4, 5_000, false);
        // Given back at 0..=3 are idle 5 s at 5,003: the four longest idle.
        assert_eq!(gone, vec![1, 2, 3, 4]);
        let gone = book.trim(0, 60_000, 4, 5_000, false);
        assert_eq!(gone, vec![5, 6]);
        assert_eq!(book.idle(), (0, 4));
        assert_eq!(book.trim(0, 60_000, 4, 5_000, true).len(), 4);
        assert_eq!(book.counts.released, 10);
        // One still waiting for its submission is never let go.
        let (l, _) = lease(&mut book, 0, 1);
        let _ = book.give(l, 7, 0);
        assert!(book.trim(6, 60_000, 0, 0, true).is_empty());
        assert_eq!(book.trim(7, 60_000, 0, 0, true).len(), 1);
    }

    /// Several recordings on one allocator: the next list takes it once the
    /// one before is closed, never while it records; it is not reset while
    /// one of its lists is still out or its newest submission has not
    /// finished; it takes at most `pack` recordings between resets.
    #[test]
    fn packed_allocators_wait_for_every_list_on_them() {
        let mut book = Book::new();
        let (mut a, how) = lease(&mut book, 0, 3);
        assert_eq!(how, "make");
        let id = a.id();
        // `a` records: another list gets another allocator.
        let (mut other, how) = lease(&mut book, 0, 3);
        assert_eq!(how, "make");
        assert_ne!(other.id(), id);
        book.closed(&mut other, 3);
        book.closed(&mut a, 3);
        // `a` closed: the next list goes on after it, without a reset.
        let (mut b, how) = lease(&mut book, 0, 3);
        assert_eq!((how, b.id()), ("continue", id));
        book.closed(&mut b, 3);
        let (mut c, how) = lease(&mut book, 0, 3);
        assert_eq!((how, c.id()), ("continue", id));
        book.closed(&mut c, 3);
        let (d, how) = lease(&mut book, 0, 3);
        // `other` takes it: `id` is full (three recordings).
        assert_eq!((how, d.id()), ("continue", other.id()));
        // `a` and `b` ran in submissions 4 and 6, `c` is still out (sent in
        // 7, not landed): not reset whatever has finished.
        let _ = book.give(a, 4, 0);
        let _ = book.give(b, 6, 0);
        assert_eq!(book.idle(), (0, 0));
        let (e, how) = lease(&mut book, 100, 3);
        assert_ne!(e.id(), id, "{how}: a list on it is still out");
        let _ = book.give(c, 7, 0);
        let (f, how) = lease(&mut book, 6, 3);
        assert_ne!(f.id(), id, "{how}: its newest submission (7) has not finished");
        let (g, how) = lease(&mut book, 7, 3);
        assert_eq!((how, g.id()), ("reset", id));
        let _ = (d, e, f, g, other);
    }

    /// A lost allocator (a list on it could not be closed) is never handed
    /// out again and is let go once its leases are back.
    #[test]
    fn a_lost_allocator_is_let_go() {
        let mut book = Book::new();
        let (a, _) = lease(&mut book, 0, 1);
        let (_, gone) = book.lost(a, 0, 0);
        assert_eq!(gone, Some(1));
        assert_eq!(book.idle(), (0, 0));
        assert_eq!(book.leased(), 0);
        let (_, how) = lease(&mut book, 0, 1);
        assert_eq!(how, "make");
        assert_eq!(book.counts.lost, 1);
    }
}
