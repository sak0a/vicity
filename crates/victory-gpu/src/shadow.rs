//! Host copies of title buffers (decision 0007, step 3 and "Copies of title
//! memory"). Title buffers are title memory, which the host GPU cannot
//! read, so a buffer a draw uses gets a persistent host buffer of its size
//! on first use (system memory shaders may also write), and the ranges each
//! submission reads (vertex, index and constant data, buffer views) are
//! brought up to date from title memory before it runs: the 64 KiB pages
//! the title wrote since they were last copied ([`crate::watch`]: write
//! watching, or read-only guards on physical-page views), all of it where
//! neither works. A title GPU address inside the buffer is the same offset
//! in its copy. Ranges shaders write go back to title memory after the
//! submission ([`Shadow::gpu_writes`]).
//!
//! shortcut: only the ranges draws are known to read are brought up to
//! date (vertex and index buffer views, constant buffers in tables, root
//! descriptors, buffer views in tables); buffers read through directly
//! indexed heaps keep what their first use copied.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{HostList, host};
use crate::watch::PAGE;

/// A title buffer's host copy.
pub(crate) struct Shadow {
    /// Title memory's pages of 4 KiB (from the one `start` lies in on), a bit
    /// each, that what shaders wrote was put into since a refresh last looked
    /// at them ([`Shadow::take_landed`]); empty until then.
    landings: Mutex<Vec<u64>>,
    /// Whether any is.
    landing: std::sync::atomic::AtomicBool,
    /// As `landings`, for `crate::cardall`'s count of its refreshes by the
    /// dwords that changed (who told a piece written, [`Shadow::count_pieces`]):
    /// noted while the general rule keeps memory of the copy on the card,
    /// taken by those refreshes; empty until then.
    landed_dw: Mutex<Vec<u64>>,
    /// The bytes of `buffer`, once asked.
    width: std::sync::OnceLock<u64>,
    pub(crate) buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
    /// Where the title buffer starts and how long it is.
    start: u64,
    len: u64,
    /// Per page of title memory from `start`'s on: the write-watch asking
    /// after which it was last copied (0: never).
    copied: Mutex<Vec<u64>>,
    /// Ranges of title memory taken whole, and the asking after which each
    /// was ([`Shadow::copy_stale`]): the longest (slot 1) and the last ones
    /// (slot 0, and with [`taken_views`] past 2 the others: the same range
    /// again in its slot, a new one in the oldest's). A page a range holds
    /// in part cannot say so in `copied`. Locked inside `copied`'s lock;
    /// mirrored into the seqlock below for lock-free reads.
    ranged: Mutex<[(usize, usize, u64); TAKEN_VIEWS_MOST]>,
    /// Seqlock mirror of `ranged` (odd while a writer updates `ranged_slots`,
    /// 0 while never ranged): lets [`Shadow::ranged`] read without locking or
    /// writing any shared cache line.
    ranged_seq: AtomicU64,
    ranged_slots: [(AtomicUsize, AtomicUsize, AtomicU64); TAKEN_VIEWS_MOST],
    /// Per page (its number) that a refresh held in part only, which
    /// `copied` cannot say: the part the last such refresh took (first
    /// address, end) and the asking after which ([`Shadow::copy_stale`],
    /// [`part_taken_on`]). Locked inside `copied`'s lock.
    part_taken: Mutex<std::collections::HashMap<usize, (usize, usize, u64)>>,
    /// Whether the memory is write-watched: unknown, yes, no.
    watched: AtomicU8,
    /// Ranges shaders of a submission not yet copied back may be writing:
    /// title memory there is older than the copy.
    pending: Mutex<Vec<(usize, usize)>>,
    /// Whether `pending` is non-empty (updated under `pending`'s lock): fast
    /// lock-free skip when no shader writes are in flight on this copy.
    pending_any: std::sync::atomic::AtomicBool,
    /// With [`relay`]: how many submissions not yet copied back declared
    /// each range of `pending` ([`Flights`]). Locked inside `pending`'s
    /// lock.
    flights: Mutex<Flights>,
    /// The copy's bytes before the submission ran, for the ranges its
    /// shaders write (`pending`), each at its offset in the copy: what the
    /// GPU wrote differs. Room for the whole copy; only those ranges' bytes
    /// are set (and read).
    before: Mutex<Option<Vec<u8>>>,
    /// Held shared while pieces of the copy are landed (`crate::land`), each
    /// its own bytes of it on several threads, and alone while title bytes
    /// go in under shader writes ([`Shadow::merge_under_writes`]), which
    /// takes `before`'s lock too. Taken ahead of that one.
    merging: RwLock<()>,
    /// With snapshots kept ([`keeps`]): which 64 KiB pieces of the snapshot
    /// hold the copy's bytes as they are now, and whether the snapshot is
    /// counted in [`KEPT_BYTES`].
    kept: Mutex<(Vec<bool>, bool)>,
    /// When the copy was last asked for (`crate::host::moment`): a window
    /// outside buffers nothing asked for in a while, and nothing holds, is
    /// let go ([`let_go_idle`]).
    used: AtomicU64,
    /// The lowest and highest title address asked for in the copy (a
    /// window is 4 MiB whatever was asked: measured for the memory line).
    asked: [AtomicU64; 2],
    /// Asks for the copy that gave no length (root views: they read from
    /// their address to the copy's end, whatever lies there).
    unsized_asks: AtomicU64,
    /// Of a window, with `VICTORY_SYNC_TELL_COUNT=1` only (`crate::synctell`,
    /// the reach of root views): the end of the highest range an ask with a
    /// length named in it (a view with its size, a draw's vertex or index
    /// buffer, indirect arguments, ...); 0 if none ever did. What a root
    /// view reads past it is not known.
    reach: AtomicU64,
    /// The frame (and one) in which the window was last counted refreshed
    /// for those counters.
    reach_frame: AtomicU64,
    /// Whether shaders were ever declared to write it.
    written: std::sync::atomic::AtomicBool,
    /// A number no other copy has had. Its address is no name for a copy:
    /// one let go and another made may share it.
    id: u64,
    /// With [`cards`], for a big title buffer: `buffer` is in the card's
    /// own memory, and this is the rest of the copy.
    card: Option<Card>,
    /// A window of title memory outside buffers, not a title buffer's copy.
    window: bool,
    /// Of a copy with two sides: only the dwords the title changed go up,
    /// as with [`send_changed`] ([`by_address`]).
    changes_only: std::sync::atomic::AtomicBool,
    /// A window in card memory the CPU maps ([`window_mapped_for`]).
    mapped: bool,
    /// With `crate::inplace`: not a copy at all. `buffer` is placed in a
    /// heap opened on the title memory itself, so shaders read and write
    /// the title's own bytes and nothing is copied either way. The heap,
    /// and the bytes from the buffer's first byte to `start` (the heap
    /// begins on a 64 KiB line; a title buffer need not).
    place: Option<(windows::Win32::Graphics::Direct3D12::ID3D12Heap, u64)>,
    /// In place, and what shaders write in it is declared as for a copy
    /// (`crate::inplace::tells`): flights hold readers of it off until they
    /// have run, and its pages are noted written when they land
    /// ([`in_place_written`]). Not for renderer port 1's region, which
    /// tells nothing by design (`crate::port`).
    place_tells: bool,
    /// Of title memory only the GPU uses (`crate::watch::gpu_only`, whole):
    /// the host copy is all there is of it. Nothing is brought up from the
    /// title, and what shaders write is not snapshotted, compared, fetched
    /// or put back (as for a copy in place).
    gpu_only: bool,
    /// R2 early-copy vs active-flight coordination:
    /// - `0`: idle (no active flight or lane submission holds it, and no early
    ///   prep worker is copying into it).
    /// - `> 0`: count of active flights / lane submissions holding this copy.
    /// - `-1`: an R2 early-prep worker holds exclusive early-copy access.
    early_state: std::sync::atomic::AtomicI32,
    /// Whether all of the copy lies in write-combined title memory, for
    /// [`wc_no_back`]: not looked yet (0), no (1), yes (2).
    wc: AtomicU8,
    /// The first copy of a new window, handed to a kept thread at its making
    /// ([`copy_ahead`]): none or done with ([`AHEAD_IDLE`]), handed and not
    /// begun, being copied, copied and not yet seen by a refresh.
    ahead: AtomicU8,
    /// The bytes that first copy took, once done.
    ahead_bytes: AtomicU64,
    /// Whether what `ahead` holds is a copy of streamed bytes
    /// ([`copy_streamed`]) rather than a new window's first copy: counted
    /// apart.
    ahead_streamed: std::sync::atomic::AtomicBool,
    /// With [`copy_streamed_wanted`]: the threads in [`Shadow::update`],
    /// [`Shadow::nothing_new`], [`Shadow::writing`], [`Shadow::placed_copy`]
    /// or [`Shadow::forward_into`] now ([`Shadow::enter`]); a copy of
    /// streamed bytes begins only with none ([`Shadow::run_streamed`]).
    users: std::sync::atomic::AtomicU32,
    /// Which pool its buffer goes to when the copy goes
    /// ([`window_pool_give`]; set where it is made): none, or [`PoolKind`].
    pool: PoolKind,
    /// Whether shaders' writes to a range of `crate::cardowns`'s list (or
    /// of `crate::cardall`) were left on the card in it: pages never taken
    /// do not go up whole then ([`Shadow::take`]), and only the dwords the
    /// title changed go up.
    card_owns: std::sync::atomic::AtomicBool,
    /// Whether `crate::cardowns` was told of it ([`Shadow::card_owns_now`]).
    card_listed: std::sync::atomic::AtomicBool,
    /// [`echo_quiet`]: the frame the title was last seen writing the copy
    /// (its making at first).
    title_seen: AtomicU64,
    /// [`echo_quiet`]: what this refresh does with landed pages
    /// ([`ECHO_COMPARE`] ...), set by [`Shadow::copy_stale`] under the copy's
    /// lock.
    echo_now: AtomicU8,
    /// [`echo_quiet`]: the copy's refreshes while quiet.
    echo_quiet_n: std::sync::atomic::AtomicU32,
    /// [`echo_quiet`]: landed pages left unread (title addresses, end), to be
    /// compared at the next refresh that compares.
    echo_owed: Mutex<Vec<(usize, usize)>>,
    /// `VICTORY_SOFT_WALK=verify`: refreshes (address, bytes) the walk said
    /// had nothing new, refreshed all the same ([`Shadow::update`]).
    walk_said: Mutex<Vec<(usize, usize)>>,
}

/// Waiter synchronization for the rare case where the lane needs a `Shadow`
/// whose `early_state == -1` (an R2 early-prep worker is mid-copy).
static EARLY_WAIT: (Mutex<()>, std::sync::Condvar) = (Mutex::new(()), std::sync::Condvar::new());
static EARLY_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Exclusive early-copy hold on a `Shadow` (`early_state == -1`): released on
/// drop, waking any lane submission waiting to acquire a [`FlightGuard`].
pub(crate) struct EarlyLock(Arc<Shadow>);

impl Drop for EarlyLock {
    fn drop(&mut self) {
        self.0.early_state.store(0, Ordering::SeqCst);
        if EARLY_WAITERS.load(Ordering::SeqCst) > 0 {
            let _g = EARLY_WAIT.0.lock().unwrap_or_else(|e| e.into_inner());
            EARLY_WAIT.1.notify_all();
        }
    }
}

/// Active-flight / lane hold on a `Shadow` (`early_state > 0`): prevents R2
/// early-prep workers from mutating `self.data` while the lane or an in-flight
/// GPU submission reads or writes this copy. Released automatically on drop.
pub(crate) struct FlightGuard(Arc<Shadow>);

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.0.early_state.fetch_sub(1, Ordering::AcqRel);
    }
}

impl FlightGuard {
    /// The copy it holds.
    pub(crate) fn shadow(&self) -> &Arc<Shadow> {
        &self.0
    }
}

/// Why [`Shadow::try_early_lock_why`] did not give the copy to an early-prep
/// worker (`crate::host::prep`'s counts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EarlyHeld {
    /// In place, or memory only the card uses: nothing to copy.
    NoCopy,
    /// Shaders of a flight not yet landed may be writing it.
    WritesPending,
    /// A submission holds it: the lane preparing one, or a flight that keeps
    /// its hold until it lands.
    Held,
    /// Another early-prep worker is copying into it.
    Busy,
}

/// What a copy in the card's memory ([`cards`]) has beside the buffer
/// shaders see.
struct Card {
    /// The CPU's side, in the PC's memory: what `data` maps. Title memory
    /// is copied into it as into any copy, and what changed in it goes to
    /// the card's side before the next submission. None for an arena whose
    /// CPU side is the arena itself (`own`), and for a CPU side in plain
    /// memory (`plain`).
    staging: Option<ID3D12Resource>,
    /// With [`card_side_plain`]: the CPU's side as plain memory of the
    /// process, no buffer the card could read; what `data` points at.
    plain: Option<PlainSide>,
    /// Of an arena with no staging buffer ([`arena_staging`]): what that
    /// buffer would hold where it is not the arena's bytes.
    own: Option<OwnSide>,
    /// The card side's bytes as they were when the submission's shaders
    /// started, in the card's memory too: made when shader writes are
    /// first declared for the copy, and compared with the card's side, on
    /// the card, after each submission that declares some.
    before: Mutex<Option<ID3D12Resource>>,
    /// Offsets of the copy whose bytes changed on the CPU's side and have
    /// not gone to the card's side yet.
    dirty: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: the offsets that went from `dirty` to the card's
    /// side, each with the number of the send that took it
    /// ([`card_dirty`]), kept until a fetch sent after it has been merged.
    /// Locked inside `dirty`'s lock.
    sent: Mutex<SentRuns>,
    /// Whether something was put into `dirty` since it was last taken.
    touched: std::sync::atomic::AtomicBool,
    /// The buffers' bytes (the title buffer's, rounded up to 64 KiB).
    size: u64,
    /// Byte offset of this chunk inside `Shadow::buffer` (0 for standalone
    /// buffers, multiple of 64 MiB for chunks of a reserved BVH arena pool).
    offset: u64,
}

/// Whether the ray-tracing arenas of the unified pool ([`by_address_in`])
/// have a staging buffer each (`VICTORY_ARENA_STAGING=1`; off by default:
/// none, the arena is its own CPU side).
///
/// An arena (`crate::memory`) is 64 MiB of memory of ours, write-watched,
/// into which the dwords the title changed in its pages are put; a copy of
/// it in the PC's memory shared with the card (the staging buffer) took
/// the arena's bytes at each refresh and the dwords that changed went up
/// from there. After a refresh the two hold the same bytes, and only
/// `crate::memory` writes the arena: 2,048 MB of staging for the 32 arenas
/// of a ray-traced run (ledger: "shared buffers made at" `by_address_in`)
/// held a second copy of them. Without it the arena is `Shadow::data`, and
/// where the arena changed since the last refresh the page's bytes from
/// then are kept until the next ([`OwnSide`]): a refresh finds the same
/// dwords changed as before (the arena against those bytes), and a send
/// reads the bytes the staging buffer would have held. Since the sends come
/// from the submission's own memory (`VICTORY_SEND_OWN`), the card never
/// read the staging buffer; with `VICTORY_SEND_OWN=0` or the up-check
/// (`VICTORY_UPCOPY_CHECK=1`), which copy from it, the arenas keep one.
pub(crate) fn arena_staging() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_ARENA_STAGING").is_some_and(|v| v == "1")
            || !crate::host::sends_own()
            || crate::host::upcheck::on()
    })
}

/// Whether the CPU side of a copy in the card's memory is plain memory of
/// the process, a block of the big-block allocator (`crate::bigalloc`),
/// instead of a buffer of the PC's memory shared with the card
/// (`VICTORY_CARD_SIDE_PLAIN=1`; off by default).
///
/// That side is what title memory is copied into and what the sends are
/// taken out of on our CPU; with the sends from the submission's own memory
/// (`VICTORY_SEND_OWN`) no command list reads it. A shared buffer is memory
/// the card's driver holds in place, a plain block is the process's own,
/// which the system may page and trim. Only where nothing hands the side to
/// the card: not with `VICTORY_SEND_OWN=0` or the up-check
/// (`VICTORY_UPCOPY_CHECK=1`), which copy from it (as for
/// [`arena_staging`]); a submission whose own memory could not be had sends
/// a plain side's ranges with the next one instead of copying from it. Read
/// once, when the first such copy is made.
pub(crate) fn card_side_plain() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("VICTORY_CARD_SIDE_PLAIN").is_some_and(|v| v == "1");
        let card_reads = !crate::host::sends_own() || crate::host::upcheck::on();
        let on = asked && !card_reads;
        tracing::info!(
            "copies in the card's memory, their CPU sides (VICTORY_CARD_SIDE_PLAIN={}): {}",
            u8::from(asked),
            if on {
                "plain memory of the process (bigalloc)"
            } else if asked {
                "buffers shared with the card: the sends do not come from the submission's own memory, or the up-check is on"
            } else {
                "buffers shared with the card, as before"
            }
        );
        on
    })
}

/// A copy's CPU side in plain memory ([`card_side_plain`]): a zeroed block
/// of the big-block allocator, given back when the copy goes.
struct PlainSide {
    at: usize,
    layout: std::alloc::Layout,
}

impl PlainSide {
    fn new(size: u64) -> Option<PlainSide> {
        let layout = std::alloc::Layout::from_size_align(usize::try_from(size).ok()?.max(1), 4096).ok()?;
        // SAFETY: a layout of a non-zero size.
        let at = unsafe { crate::bigalloc::alloc(layout, true) };
        (!at.is_null()).then_some(PlainSide { at: at as usize, layout })
    }
}

impl Drop for PlainSide {
    fn drop(&mut self) {
        // SAFETY: the block `new` made, with its layout; the copy that
        // pointed at it is going.
        unsafe { crate::bigalloc::dealloc(self.at as *mut u8, self.layout) };
    }
}

/// Since the start: copies with a CPU side in plain memory whose ranges went
/// with a later submission, as the submission had no memory of its own for
/// them (`crate::host`'s card plan).
pub(crate) static PLAIN_RESENT: AtomicU64 = AtomicU64::new(0);

/// The bytes of the CPU sides of the copies in the card's memory alive now:
/// in plain memory ([`card_side_plain`]), and in buffers shared with the
/// card. (Arenas that are their own CPU side, [`arena_staging`], are in
/// neither.)
pub(crate) fn card_side_bytes() -> [u64; 2] {
    let mut bytes = [0u64; 2];
    for shadow in carded_copies() {
        if let Some(card) = &shadow.card {
            if card.plain.is_some() {
                bytes[0] += card.size;
            } else if card.staging.is_some() {
                bytes[1] += card.size;
            }
        }
    }
    bytes
}

/// The CPU side of an arena with no staging buffer ([`arena_staging`]):
/// what the staging buffer would hold is the arena's bytes but in the pages
/// kept here.
#[derive(Default)]
struct OwnSide(Mutex<OwnPages>);

#[derive(Default)]
struct OwnPages {
    /// By page ([`PAGE`]) of the arena: its bytes as of the last refresh
    /// that took them, for pages the arena changed in since (and the parts
    /// a refresh took of a page none took whole yet).
    saved: std::collections::HashMap<usize, Box<[u8]>>,
    /// Pages a refresh took whole. Before that a page reads as zeros (a
    /// fresh staging buffer's bytes) but for what `saved` has, and its first
    /// refresh sends it whole, as the first refresh of a page of a copy
    /// does.
    taken: Vec<bool>,
    /// How many of `taken` are set.
    taken_count: usize,
}

/// Held while `crate::memory` writes an arena with no staging buffer
/// ([`Shadow::arena_write`]): a refresh or a send waits for it.
pub(crate) struct ArenaWrite<'a> {
    _held: std::sync::MutexGuard<'a, OwnPages>,
}

/// Whether the host copies of big title buffers are in the card's own
/// memory (on by default since run 75 showed it holds: the BVH skinning
/// list went from 50.5 to 4.5 ms on the card; `VICTORY_CARD_BUFFERS=0`
/// keeps every copy in the PC's memory, as before. Read when a copy is
/// made, so it takes a fresh start).
///
/// Every host copy was a buffer in the PC's memory that the card reads
/// and writes over the bus, so that our code can fill it and compare it.
/// The title's shaders read almost all their buffer data from a few big
/// title buffers (in the gameplay frame of run 69, 190-330 MB of distinct
/// ranges of the 174 MB heap per list against 0-13 MB elsewhere), and a
/// skinning dispatch of ONE group of 32 threads took 1.8 ms on the card
/// (run 70): the time of some 170 loads one after the other, not of the
/// arithmetic.
///
/// With the switch, a title buffer of [`card_limits`]' size or more has two
/// sides. Shaders see `Shadow::buffer`, in the card's memory. The CPU's
/// side (`Card::staging`, what `Shadow::data` maps) takes title memory as
/// before, and the ranges that changed in it are copied to the card's side
/// before each submission (`Host::card_before`). What shaders wrote is
/// found on the card: after the submission's lists a compute pass of ours
/// compares each declared range, by 64 KiB piece, with the card side's
/// bytes from before (`Card::before`), and only the pieces that differ are
/// fetched and merged into title memory, byte by byte as
/// [`Shadow::copy_back`] does (`Host::card_back`, [`Shadow::card_merge`]).
/// No snapshot is taken and nothing is compared on the CPU for such a copy.
///
/// What it assumes is what [`keeps`] assumes: shaders write a copy only in
/// ranges declared as written. A write outside them is seen by later
/// shaders, as before, and goes back to the title the next time a declared
/// range holds its piece (before: never).
pub(crate) fn cards() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_BUFFERS").is_none_or(|v| v != "0"))
}

/// Default `(min_mb, max_mb)` for [`card_limits`] chosen from the adapter's
/// local VRAM budget (`DXGI_QUERY_VIDEO_MEMORY_INFO.Budget`), in bytes.
///
/// - Unknown (`None`, e.g. WARP) or `<= 12 GiB` (8–12 GB cards, whose WDDM
///   budget is below 12 GiB): `(16, 512)` MiB, matching the 12 GB baseline.
/// - `> 12 GiB` and `< 20 GiB` (16 GB cards, whose WDDM budget is typically
///   ~13.5–15.2 GiB): `(4, 2048)` MiB.
/// - `>= 20 GiB` (24–32+ GB cards): `(1, (budget_mb / 4).min(8192))` MiB,
///   capping at 25% of local budget (at most 8 GiB) so "before" twins (up to 2x)
///   still leave headroom for textures and render targets.
fn default_card_limits_mb(local_vram_budget: Option<u64>) -> (u64, u64) {
    let Some(budget_bytes) = local_vram_budget else {
        return (16, 512);
    };
    let budget_mb = budget_bytes >> 20;
    const TWELVE_GIB_MB: u64 = 12 * 1024;
    const TWENTY_GIB_MB: u64 = 20 * 1024;
    if budget_mb <= TWELVE_GIB_MB {
        (16, 512)
    } else if budget_mb < TWENTY_GIB_MB {
        (4, 2048)
    } else {
        (1, (budget_mb / 4).min(8192))
    }
}

/// Resolve `(min_bytes, max_bytes)` from the adapter's local VRAM budget and
/// optional explicit MiB overrides from `VICTORY_CARD_BUFFERS_MIN_MB` /
/// `VICTORY_CARD_BUFFERS_MB`.
fn resolve_card_limits(
    local_vram_budget: Option<u64>,
    min_mb_override: Option<u64>,
    max_mb_override: Option<u64>,
) -> (u64, u64) {
    const MIB: u64 = 1 << 20;
    let (default_min_mb, default_max_mb) = default_card_limits_mb(local_vram_budget);
    let min_bytes = min_mb_override.unwrap_or(default_min_mb).saturating_mul(MIB).max(MIB);
    let max_bytes = max_mb_override.unwrap_or(default_max_mb).saturating_mul(MIB);
    (min_bytes, max_bytes)
}

/// The smallest title buffer whose copy goes to the card's memory, and the
/// most bytes of such copies (their "before" twins not counted: a copy
/// shaders write takes its size twice), both in bytes:
/// `VICTORY_CARD_BUFFERS_MIN_MB` and `VICTORY_CARD_BUFFERS_MB`.
/// Defaults scale with the adapter's local VRAM budget (16 MiB / 512 MiB on
/// `<= 12 GiB` budgets, 4 MiB / 2048 MiB on 16 GB cards, 1 MiB / up to 8192 MiB
/// on `>= 20 GiB` budgets), and explicit env vars always override.
fn card_limits() -> (u64, u64) {
    static LIMITS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *LIMITS.get_or_init(|| {
        let env_mb = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let vram_budget = crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget);
        let (mut min_bytes, max_bytes) = resolve_card_limits(
            vram_budget,
            env_mb("VICTORY_CARD_BUFFERS_MIN_MB"),
            env_mb("VICTORY_CARD_BUFFERS_MB"),
        );
        // `VICTORY_CARD_BUFFERS_MIN_KB` (after fxceless c36971b2) says the
        // least size in KiB, so that it can go under 1 MiB: 64 is every title
        // buffer. Copies under 1 MiB are nearly all there are and few bytes;
        // in the PC's memory every load, store and atomic a shader does on
        // them crosses the bus.
        if let Some(kib) = std::env::var("VICTORY_CARD_BUFFERS_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok())
            && kib > 0
        {
            min_bytes = kib << 10;
        }
        if card_all() {
            min_bytes = 0;
        }
        tracing::info!(
            vram_budget_mb = vram_budget.map(|b| b >> 20),
            card_buffers_min_kb = min_bytes >> 10,
            card_buffers_max_mb = max_bytes >> 20,
            "card buffer limits"
        );
        (min_bytes, max_bytes)
    })
}

/// Bytes alive of copies' card sides, and of their "before" twins.
static CARD_BYTES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Bytes of title-memory-by-address (RT BVH) arenas placed in local VRAM.
static BY_ADDRESS_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes of them placed in the PC's memory instead (no room on the card),
/// which every ray step through them reads over the bus. Never counted
/// down: arenas live as long as the process.
static BY_ADDRESS_PC_BYTES: AtomicU64 = AtomicU64::new(0);

/// Title memory by address: bytes of its copies on the card and in the PC's
/// memory (for `crate::memory`'s line).
pub(crate) fn by_address_bytes() -> [u64; 2] {
    [BY_ADDRESS_CARD_BYTES.load(Ordering::Relaxed), BY_ADDRESS_PC_BYTES.load(Ordering::Relaxed)]
}

/// Up to what share of the card's memory budget, in percent, copies of
/// title memory by address (the ray-tracing structures' arenas) are made in
/// the card's memory (`VICTORY_MEMORY_CARD_SHARE`, 97; past it, in the PC's).
/// They are never given back, and the frame takes some 40-70 ms longer once
/// the card is over its budget (docs/ray-tracing-cost.md); the video memory
/// policy aims under 90%, so 90 keeps that room for what comes later (the
/// arenas past it are read over the bus: not measured yet).
fn by_address_share() -> u64 {
    static SHARE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SHARE.get_or_init(|| {
        std::env::var("VICTORY_MEMORY_CARD_SHARE")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|p| (1..=100).contains(p))
            .unwrap_or(97)
    })
}

/// Local-VRAM buffer breakdown for the HUD: `[card_buffers_and_windows, bvh_arenas]`.
pub(crate) fn vram_breakdown() -> [u64; 2] {
    let bvh = BY_ADDRESS_CARD_BYTES.load(Ordering::Relaxed);
    let win = WINDOW_CARD_BYTES.load(Ordering::Relaxed).saturating_sub(bvh);
    let buf = CARD_BYTES[0].load(Ordering::Relaxed)
        + CARD_BYTES[1].load(Ordering::Relaxed)
        + win
        + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed);
    [buf, bvh]
}

/// Whether the texture queue leaves room on the card for the card copies
/// of title buffers that are not made yet
/// (`VICTORY_CARD_ROOM_FOR_BUFFERS=1`; off by default).
///
/// The copies are made in one burst when the world loads (run 189: 94 of
/// its 95 within two seconds, right before the first world frame), and
/// [`card_for`] makes one only while the card is under eight tenths of its
/// budget. That held as long as the textures picked by index filled the
/// card after the burst. Since the texture queue keeps packed neighbours
/// (52b8060) it fills the card while the world loads: 85% and more at the
/// burst in runs 190 to 192, so one copy of 95 was made, the CPU looked
/// for shader writes in 600 to 720 MB a frame where it had been 30, and
/// the frame went from about 240 to 370-470 ms.
///
/// With the switch, the texture queue's rule (`resource::room`) counts the
/// part of [`card_limits`]' second number that no copy has taken yet as
/// used, and a copy may be made up to nine tenths of the budget: the room
/// it takes was kept for it. After the burst what is kept is what the
/// burst left of the limit (87 MB of 1,024 in run 189).
///
/// On by default from the build after run 199
/// (`VICTORY_CARD_ROOM_FOR_BUFFERS=0`: off, as before). Run 193 had it on and still made 31 copies of 95: the copies
/// and the world's render targets (+1,603 MB) arrive in the same first
/// world frame and raced for the 448 MB left under the line, and a copy
/// turned down is not asked for again (`lookup` asks once), while its room
/// went on being kept (616 MB to the end of the run). So now: the texture
/// queue also keeps room for the targets (`resource::targets_room_kept`),
/// a copy is made up to 97 hundredths of the budget (its room was kept),
/// and the room of a copy turned down is given up ([`CARD_REFUSED`]).
fn card_room_kept_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ROOM_FOR_BUFFERS").is_none_or(|v| v != "0"))
}

/// Title buffers big enough for a copy in the card's memory that were
/// turned down for want of room, since the start, and their bytes: their
/// copies stay in the PC's memory for as long as the title keeps the
/// buffers, so no room is kept for them any more.
static CARD_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes of the card's memory the texture queue leaves free for card
/// copies of title buffers not made yet ([`card_room_kept_on`]): 0 with
/// the switch off or without card copies.
pub(crate) fn card_room_kept() -> u64 {
    if !card_room_kept_on() || !cards() {
        return 0;
    }
    // Not more than such copies came to in any session, whatever they may
    // come to: on a card of 24 GB a quarter of its budget was kept for them,
    // 5 GB that never came (941 MB in 97 copies after fifteen minutes), and
    // no texture was made any more with 5 GB of the card free (session
    // play-1125-0127: 1,453 passes refused, the ground and people black).
    const SEEN: u64 = 1 << 30;
    card_limits().1.min(SEEN).saturating_sub(CARD_BYTES[0].load(Ordering::Relaxed) + CARD_REFUSED[1].load(Ordering::Relaxed))
}

/// The copies in the card's memory.
static CARDED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// Since the last frame line: bytes copied to card sides and the ranges
/// they were; pieces compared on the card, pieces fetched and their
/// bytes; the waits for the card the fetches added and their microseconds.
pub(crate) static CARD_STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Bytes of buffer copies in the card's memory and in windows (for the
/// memory pressure log, [`crate::residency`]).
pub(crate) fn live_span_bytes() -> u64 {
    CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed)
}

/// [`CARD_STATS`], taken; then the copies in the card's memory, their
/// bytes and their "before" twins' bytes.
pub(crate) fn card_stats() -> [u64; 10] {
    let mut out = [0u64; 10];
    for (i, stat) in CARD_STATS.iter().enumerate() {
        out[i] = stat.swap(0, Ordering::Relaxed);
    }
    out[7] = CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|w| w.strong_count() > 0).count() as u64;
    out[8] = CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed);
    out[9] = CARD_BYTES[1].load(Ordering::Relaxed);
    out
}

/// The bytes of the hashes kept on the card for a copy of `size` bytes: 16
/// for each 64 KiB piece (a copy that does not start on a piece boundary
/// has one piece more).
pub(crate) fn card_hash_bytes(size: u64) -> u64 {
    (size / PIECE as u64 + 2) * 16
}

/// A buffer of `size` bytes in the card's memory for a title buffer's
/// copy, if the copy is to be there: [`cards`] is on, the size is within
/// [`card_limits`] and below 1 GiB (the compare counts in 32 bits), and the
/// host has what it takes (`Host::card_ready`).
fn card_for(size: u64) -> Option<ID3D12Resource> {
    let there = card_room_for(size);
    if there.is_some() || !card_all() || size >= 1 << 30 {
        return there;
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    let (buffer, _) = host.shared_buffer_as(size, crate::host::SharedFor::Buffer)?;
    CARD_BYTES[0].fetch_add(size, Ordering::Relaxed);
    Some(buffer)
}

/// Whether every title buffer's copy has two sides, however small
/// (`VICTORY_CARD_ALL=1`; off by default).
///
/// A copy with one side, in the PC's memory, is what the card reads while
/// our refreshes write it: a submission that is prepared changes it under
/// the ones in the air ahead of it. The title's CPU does not write what they
/// still read, but its own buffer copies are done by us at preparing
/// (`crate::host::send` has the order of those right for copies with two
/// sides), and so are the bytes put in beside shaders' writes.
fn card_all() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ALL").is_some_and(|v| v == "1"))
}

/// [`card_for`] in the card's own memory.
fn card_room_for(size: u64) -> Option<ID3D12Resource> {
    if !cards() {
        return None;
    }
    let (least, most) = card_limits();
    if size < least || size >= 1 << 30 {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    // Only while the card has room: with this copy on it, a fifth of the
    // budget the system gives us must still be free. Copies are made when
    // the world loads, before the textures fill the card; the texture
    // queue's own rule (`resource::room`: nine tenths of the budget) counts
    // them, so the card's use stays where it was and the textures' share
    // shrinks by the copies' bytes, at most `card_limits`' second number.
    // (With `card_room_kept_on` the texture queue kept this copy's room
    // free, and the copy may go up to the queue's own line.)
    let hundredths = if card_room_kept_on() { 97 } else { 80 };
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 100 * hundredths
    {
        // Said, with the numbers it was decided by: run 193 made 31 copies
        // of 95 and no line named the others. The first 64, then every
        // 32nd.
        let n = CARD_REFUSED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = CARD_REFUSED[1].fetch_add(size, Ordering::Relaxed) + size;
        if n <= 64 || n.is_multiple_of(32) {
            tracing::info!(
                "no card copy for a title buffer of {} KiB: the card has {} MB in use of a budget of {} MB and a copy is made up to \
                 {} MB; the copies made hold {} MB of at most {} MB; {} buffers turned down so far ({} MB), frame {}",
                size >> 10,
                used >> 20,
                budget >> 20,
                (budget / 100 * hundredths) >> 20,
                CARD_BYTES[0].load(Ordering::Relaxed) >> 20,
                most >> 20,
                n,
                bytes >> 20,
                crate::frame::current()
            );
        }
        return None;
    }
    if CARD_BYTES[0].fetch_add(size, Ordering::Relaxed) + size > most {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    if buffer.is_none() {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// The most bytes of windows outside buffers whose copies go to the card's
/// memory (`VICTORY_CARD_WINDOWS_MB`; 0, the default, none).
///
/// Windows are two thirds of the PC memory the card shares (run 104: 861
/// windows, 3,552 MB of 5,400), and every draw that takes vertices, indices
/// or constants from the title's own allocator reads them over the bus.
/// Shaders write none of them (run 91: "0.0 MB compared in 0 ranges of
/// windows"), so a window on the card needs only what a card copy has
/// already: the CPU's side takes title memory as before, and what changed
/// in it goes up before each submission. No hashes, no compare, no fetch,
/// unless a shader does declare a write to it one day.
///
/// A window goes to the card while there is room under this number and
/// while the card is under [`windows_gate_percent`] of its budget (80 by
/// default: a fifth of it free), as title buffers do
/// (`card_for`): textures keep their room, and once they have filled the
/// card later windows stay where they are. The CPU's side stays in the PC's
/// memory, so the memory shared with the card does not shrink by this
/// alone; what moves is what shaders read.
fn window_card_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_CARD_WINDOWS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
    })
}

/// Bytes alive of windows' card sides ([`window_card_most`]).
static WINDOW_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// A buffer in the card's memory for a window of `size` bytes, if it is to
/// be there ([`window_card_most`]).
fn window_card_for(size: u64) -> Option<ID3D12Resource> {
    let there = window_room_for(size);
    if there.is_some() || !windows_own() || !cards() {
        return there;
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    let (buffer, _) = host.shared_buffer_as(size, crate::host::SharedFor::Window)?;
    WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed);
    Some(buffer)
}

/// The most bytes of windows outside buffers that lie in the card's memory
/// and are filled by the CPU through the bus (`VICTORY_WINDOWS_BAR_MB`; 0, the
/// default, none): one buffer (`D3D12_HEAP_TYPE_GPU_UPLOAD`), no CPU's side, no
/// copy to send and no list of changes, unlike [`window_card_most`]. The CPU
/// only writes them, as no shader is declared to write a window; if one were,
/// its snapshot and compare would read through the bus, right but slow. In a
/// captured frame the lists take 26 ms of the card instead of 29, the frame 32
/// instead of 36; filling them costs the CPU what it did.
///
/// Windows go there while the card is under [`windows_gate_percent`] of its
/// budget, as with [`window_room_for`], which this comes before.
fn window_mapped_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_WINDOWS_BAR_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
    })
}

/// Bytes alive of windows in card memory the CPU maps.
static WINDOW_MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);

/// A buffer for a window of `size` bytes in card memory the CPU maps, if it is
/// to be there ([`window_mapped_most`]).
fn window_mapped_for(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let most = window_mapped_most();
    if most == 0 {
        return None;
    }
    let host = host()?;
    if let Some([budget, used, ..]) = host.video_memory()
        && windows_gated(budget, used, size)
    {
        return None;
    }
    if WINDOW_MAPPED_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let made = host.mapped_card_buffer(size, true);
    if made.is_none() {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    made
}

/// Up to what share of the card's memory budget, in percent, a new window
/// outside buffers is given room on the card ([`window_room_for`],
/// [`window_mapped_for`]; `VICTORY_WINDOWS_GATE_PERCENT`, 80, from 50 to 95).
/// Past it the window stays in the PC's memory, and textures keep the room.
pub(crate) fn windows_gate_percent() -> u64 {
    static PERCENT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PERCENT.get_or_init(|| {
        std::env::var("VICTORY_WINDOWS_GATE_PERCENT").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(80).clamp(50, 95)
    })
}

/// Since the last memory line: windows refused room on the card by
/// [`windows_gate_percent`], and their bytes.
pub(crate) static WINDOWS_GATED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether a window of `size` bytes is refused room on the card with `used`
/// of `budget` in use ([`windows_gate_percent`]); counted if it is.
fn windows_gated(budget: u64, used: u64, size: u64) -> bool {
    let gated = used + size > budget / 100 * windows_gate_percent();
    if gated {
        WINDOWS_GATED[0].fetch_add(1, Ordering::Relaxed);
        WINDOWS_GATED[1].fetch_add(size, Ordering::Relaxed);
    }
    gated
}

/// Whether windows outside buffers have two sides too, so that submissions
/// in the air read the bytes they were prepared with (`VICTORY_WINDOWS_OWN=1`;
/// off by default: it takes the windows' bytes again, 3.3 GB in capture
/// replay2, and what changes in them under submissions in the air is what the
/// title's CPU writes, which it does not while they read it).
fn windows_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOWS_OWN").is_some_and(|v| v == "1"))
}

/// [`window_card_for`] in the card's own memory.
fn window_room_for(size: u64) -> Option<ID3D12Resource> {
    let most = window_card_most();
    if most == 0 || !cards() {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    if let Some([budget, used, ..]) = host.video_memory()
        && windows_gated(budget, used, size)
    {
        return None;
    }
    if WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    if buffer.is_none() {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// A buffer in the card's memory for a window of streamed geometry at
/// `start`, `len` bytes (`crate::geomcard`, `VICTORY_GEOMETRY_ON_CARD=1`),
/// counted as a window's on the card.
fn geometry_card_for(start: u64, len: u64) -> Option<ID3D12Resource> {
    if !crate::geomcard::on() || !cards() {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    let buffer = crate::geomcard::card_side(start, len, host.video_memory(), || host.uav_buffer(len))?;
    WINDOW_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
    Some(buffer)
}

/// What went up, by send: its number, and the offsets, in order and joined
/// (a refresh sends thousands of runs of a few words).
#[derive(Default)]
struct SentRuns(Vec<(u64, Vec<(usize, usize)>)>);

impl SentRuns {
    #[cfg(test)]
    fn note(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        self.note_joined(number, joined(ranges));
    }

    /// `ranges` are in order and joined.
    fn note_joined(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        if ranges.is_empty() {
            return;
        }
        match self.0.iter_mut().find(|s| s.0 == number) {
            Some((_, all)) => *all = joined([std::mem::take(all), ranges].concat()),
            None => self.0.push((number, ranges)),
        }
    }

    /// Sends up to `number` are of no use any more.
    fn forget(&mut self, number: u64) {
        self.0.retain(|s| s.0 > number);
    }

    /// Adds to `out` what sends after `number` took of `[from, to)`.
    fn near(&self, number: u64, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
        for (_, ranges) in self.0.iter().filter(|s| s.0 > number) {
            let first = ranges.partition_point(|r| r.1 <= from);
            out.extend(ranges[first..].iter().take_while(|r| r.0 < to).copied());
        }
    }

    #[cfg(test)]
    fn of(all: &[(usize, usize, u64)]) -> SentRuns {
        let mut sent = SentRuns::default();
        for &(a, b, number) in all {
            sent.note(number, vec![(a, b)]);
        }
        sent
    }
}

/// The copies in the card's memory whose CPU side changed since they were
/// last asked: each with the changed offsets, in order and joined where
/// they touch. The ranges are taken: the caller copies them to the card's
/// side (`Host::card_before`).
///
/// With [`relay`], `sent_as` is the number of the send that takes them
/// (`crate::host`'s order of the queue): each range is noted with it, in
/// the same lock that took it, so that a merge of pieces fetched before
/// that send knows the card did not hold these bytes yet
/// ([`Shadow::card_merge_relay`]). Notes of sends that every fetch still to
/// be merged came after are dropped.
pub(crate) fn card_dirty(sent_as: u64) -> (Vec<(Arc<Shadow>, Vec<(usize, usize)>)>, Vec<FlightGuard>) {
    let mut out = Vec::new();
    let mut guards = Vec::new();
    let mut carded = CARDED.lock().unwrap_or_else(|e| e.into_inner());
    let fetched = RELAY_FETCHED.load(Ordering::Acquire);
    carded.retain(|weak| {
        let Some(shadow) = weak.upgrade() else {
            return false;
        };
        let touched = shadow.card.as_ref().is_some_and(|c| c.touched.load(Ordering::Acquire));
        if !touched {
            return true;
        }
        // If an R2 early-prep worker is currently copying into this card shadow
        // (and this submission itself did not acquire a FlightGuard on it, so it
        // does not use it), leave it touched for the next submission.
        let guard = if crate::host::prep::wanted() {
            let Some(guard) = shadow.try_acquire_flight_now() else {
                return true;
            };
            Some(guard)
        } else {
            None
        };
        let ranges = shadow
            .card
            .as_ref()
            .filter(|c| c.touched.swap(false, Ordering::AcqRel))
            .map(|c| {
                let mut dirty = c.dirty.lock().unwrap_or_else(|e| e.into_inner());
                let ranges = joined(std::mem::take(&mut *dirty));
                if relay() {
                    let mut sent = c.sent.lock().unwrap_or_else(|e| e.into_inner());
                    sent.forget(fetched);
                    sent.note_joined(sent_as, ranges.clone());
                }
                ranges
            })
            .unwrap_or_default();
        if !ranges.is_empty() {
            out.push((shadow, ranges));
            guards.extend(guard);
        }
        true
    });
    (out, guards)
}

/// Diagnostics (`crate::host::upcheck`, nothing in the air): copies whose
/// pages the write watch and the guards hold for unchanged since they were
/// taken, compared with title memory, `most` bytes a call in turn. `say` gets
/// the copy, the title address of a page that is not the same, the words that
/// differ and the first of them (its address, the copy's value, title
/// memory's). Returns the bytes compared.
pub(crate) fn stale_pages(most: usize, say: &mut dyn FnMut(&Shadow, usize, usize, (usize, u32, u32))) -> usize {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut all: Vec<Arc<Shadow>> = buffers_read().values().filter_map(|e| e.shadow.clone()).collect();
    all.extend(LOOSE.read().unwrap_or_else(|e| e.into_inner()).values().cloned());
    // (Not a window whose first copy ahead no refresh has seen yet: its
    // stamps may run ahead of its bytes, `copy_ahead`.)
    all.retain(|s| {
        s.place.is_none() && !s.gpu_only && s.watched.load(Ordering::Relaxed) == 1 && s.ahead.load(Ordering::Acquire) == AHEAD_IDLE
    });
    all.sort_by_key(|s| s.id);
    // (A window under several keys once, `window_reuse`.)
    all.dedup_by_key(|s| s.id);
    let next = NEXT.load(Ordering::Relaxed);
    let turn = all.partition_point(|s| s.id < next);
    let mut done = 0;
    let mut title = vec![0u8; PAGE];
    for shadow in all[turn..].iter().chain(&all[..turn]) {
        if done >= most {
            NEXT.store(shadow.id, Ordering::Relaxed);
            break;
        }
        let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
        // (What it finds written stays noted for the next refresh.)
        let Some((_, written)) = crate::watch::writes(start, end, true) else {
            continue;
        };
        let written: std::collections::HashMap<usize, u64> = written.into_iter().collect();
        let copied = shadow.copied.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (i, &at) in copied.iter().enumerate() {
            let page = start / PAGE + i;
            if at == 0 || written.get(&page).is_some_and(|&w| w > at) {
                continue;
            }
            let (lo, hi) = ((page * PAGE).max(start), ((page + 1) * PAGE).min(end));
            let title = &mut title[..hi - lo];
            if !crate::host::read_into(lo as *const u8, title) {
                continue;
            }
            done += hi - lo;
            // SAFETY: inside the mapping; nothing is in the air and the
            // submission lock is held.
            let held = unsafe { std::slice::from_raw_parts(shadow.data.add(lo - start).cast_const(), hi - lo) };
            if held == title {
                continue;
            }
            let word = |b: &[u8], k: usize| u32::from_le_bytes([b[k], b[k + 1], b[k + 2], b[k + 3]]);
            let differ: Vec<usize> = (0..(hi - lo) & !3).step_by(4).filter(|&k| word(held, k) != word(title, k)).collect();
            // Written meanwhile: not stale, and the next refresh sees it.
            let again = crate::watch::writes(lo, hi, true).is_none_or(|(_, w)| w.iter().any(|&(p, w)| p == page && w > at));
            if let Some(&k) = differ.first()
                && !again
            {
                say(shadow, lo, differ.len(), (lo + k, word(held, k), word(title, k)));
            }
        }
    }
    done
}

/// Copies of memory (from, to, bytes: apart), on several threads if they are
/// many.
pub(crate) fn copy_all(copies: Vec<(usize, usize, usize)>) {
    let bytes: usize = copies.iter().map(|c| c.2).sum();
    if bytes > 4 << 20 {
        wide(copy_jobs(copies));
        return;
    }
    for (src, dst, len) in copies {
        // SAFETY: the caller's ranges.
        unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) };
    }
}

/// A title buffer copy was done on the CPU into `[dst, dst + len)`: all of it
/// goes up to the copies in the card's memory that hold it, whether their
/// CPU side held the same before or not. Left out is what shaders in the air
/// may be writing (such a copy waits for them, or is done on the card).
pub(crate) fn send_copied(dst: usize, len: usize) {
    for shadow in carded_copies() {
        let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
        let (from, to) = (dst.max(start), (dst + len).min(end));
        if from >= to {
            continue;
        }
        // (An arena that is its own CPU side: as the copy into a staging
        // buffer, all of it goes up. The title copies nothing into an arena,
        // memory of ours.)
        if let Some(own) = shadow.own_side() {
            let start = shadow.start as usize;
            shadow.own_refresh(own, from - start, to - start, true);
            continue;
        }
        if !shadow.pending_any.load(Ordering::Acquire) {
            shadow.copy(from, to);
            continue;
        }
        let busy: Vec<(usize, usize)> =
            shadow.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().filter(|&(a, b)| a < to && b > from).collect();
        for (a, b) in outside(from, to, busy) {
            shadow.copy(a, b);
        }
    }
}

/// The copies in the card's memory (diagnostics: `crate::host::upcheck`).
pub(crate) fn carded_copies() -> Vec<Arc<Shadow>> {
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(std::sync::Weak::upgrade).collect()
}

/// Ranges in order, those that overlap or touch as one.
fn joined(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    // (The sort that finds what is in order already: they come as a few
    // stretches of tens of thousands in order, put behind one another.)
    ranges.sort();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// Runs of pieces to hash again (`Host::card_before`), those that overlap
/// or touch as one, in order: every piece of `runs` is in the result once
/// and no other piece is. Ranges sent up lie close together (514 a frame
/// for 87 MB in run 102), and each had a pass of its own over its pieces,
/// so a piece that held several ranges was hashed once for each.
pub(crate) fn joined_piece_runs(mut runs: Vec<CardSpan>) -> Vec<CardSpan> {
    runs.sort_unstable_by_key(|r| r.first);
    let mut out: Vec<CardSpan> = Vec::new();
    for run in runs {
        match out.last_mut() {
            Some(last) if run.first <= last.first + last.pieces => {
                last.pieces = last.pieces.max(run.first + run.pieces - last.first);
                last.to = last.to.max(run.to);
            }
            _ => out.push(run),
        }
    }
    out
}

/// A declared range of a copy in the card's memory, as the compare on the
/// card takes it: its offsets in the copy, its first 64 KiB piece (pieces
/// are cut at multiples of 64 KiB of title memory; piece 0 holds offset
/// 0), how many pieces hold it, and where the copy starts in piece 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardSpan {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) first: u32,
    pub(crate) pieces: u32,
    pub(crate) skew: u32,
}

/// [`CardSpan`] for offsets `[from, to)` (`from < to`) of a copy of title
/// memory from `start` on.
fn card_span_of(start: usize, from: usize, to: usize) -> CardSpan {
    let pieces = pieces_of(start, from, to);
    CardSpan {
        from: from as u32,
        to: to as u32,
        first: pieces.start as u32,
        pieces: pieces.len() as u32,
        skew: (start % PIECE) as u32,
    }
}

/// The offsets of piece `i` of `span` that lie in the span, for a copy of
/// `len` bytes of title memory from `start` on: what is fetched and merged
/// of a piece the compare found differing.
fn card_piece_of(start: usize, len: usize, span: &CardSpan, i: u32) -> (usize, usize) {
    let (lo, hi) = piece_at(start, len, (span.first + i) as usize);
    (lo.max(span.from as usize), hi.min(span.to as usize))
}

/// The offsets [`Shadow::card_hashed`] gives, for a card's buffer of `size`
/// bytes for title memory from `start` on.
fn card_hashed_of(start: usize, size: usize, piece: usize) -> (usize, usize) {
    let (lo, hi) = piece_at(start, size, piece);
    (lo & !15, hi.next_multiple_of(16))
}

#[cfg(test)]
mod card_tests {
    use super::{CardSpan, PIECE, card_hashed_of, card_piece_of, card_span_of, joined, joined_piece_runs};

    /// Joined runs hold every piece of the runs given, once, and no other.
    #[test]
    fn piece_runs_join_without_losing_or_adding_pieces() {
        let run = |first: u32, pieces: u32| CardSpan {
            from: first * 65536,
            to: (first + pieces) * 65536,
            first,
            pieces,
            skew: 7,
        };
        let runs = vec![run(40, 1), run(3, 2), run(4, 1), run(5, 3), run(40, 1), run(9, 1), run(41, 2), run(100, 1)];
        let mut wanted: Vec<u32> = runs.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let joined = joined_piece_runs(runs);
        let got: Vec<u32> = joined.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
        assert_eq!(got, wanted);
        assert_eq!(joined.iter().map(|r| (r.first, r.pieces)).collect::<Vec<_>>(), [(3, 5), (9, 1), (40, 3), (100, 1)]);
        assert!(joined.iter().all(|r| r.skew == 7));
        assert!(joined_piece_runs(Vec::new()).is_empty());
    }

    /// The offsets the compare's shader takes for a piece (`CARD_COMPARE`
    /// in host.rs), before it widens them to 16 bytes.
    fn shader_piece(span: &CardSpan, i: u32) -> (u32, u32) {
        let piece = span.first + i;
        let lo = piece * 65536;
        let lo = if lo > span.skew { lo - span.skew } else { 0 };
        let hi = (piece + 1) * 65536 - span.skew;
        (lo.max(span.from), hi.min(span.to))
    }

    /// The pieces of a span cover it without gaps, and the shader's
    /// arithmetic names the same bytes as ours.
    #[test]
    fn the_shader_and_the_merge_cut_the_same_pieces() {
        for start in [0usize, 4096, PIECE - 16, PIECE, 3 * PIECE + 0x1f00, 0xd_b790_df00] {
            let len = 5 * PIECE + 4096;
            for (from, to) in [(0, len), (0, 1), (16, PIECE), (PIECE - 4, PIECE + 4), (2 * PIECE, len), (12345, 4 * PIECE + 7)] {
                let span = card_span_of(start, from, to);
                let mut at = from;
                for i in 0..span.pieces {
                    let (lo, hi) = card_piece_of(start, len, &span, i);
                    assert_eq!(lo, at, "{start:#x} {from} {to} piece {i}");
                    assert!(hi > lo && hi - lo <= PIECE);
                    assert_eq!(shader_piece(&span, i), (lo as u32, hi as u32), "{start:#x} {from} {to} piece {i}");
                    at = hi;
                }
                assert_eq!(at, to, "{start:#x} {from} {to}");
            }
        }
    }

    /// Changed ranges are joined where they overlap or touch, and only there.
    /// What is fetched of a piece to hash it is what the shader hashes.
    #[test]
    fn a_piece_is_hashed_here_as_on_the_card() {
        for start in [0usize, 0x10_0000, 0xd_5edb_c780, 0x12_3456_7008] {
            for size in [1usize << 16, 5 << 16, 0x20_0000] {
                let span = card_span_of(start, 0, size);
                for i in 0..span.pieces {
                    // As `CARD_COMPARE` has it.
                    let (piece, skew, size) = (span.first + i, span.skew, size as u32);
                    let lo = (piece * 65536).saturating_sub(skew);
                    let hi = ((piece + 1) * 65536 - skew).min(size);
                    let shader = (lo & !15, (hi + 15) & !15);
                    let here = card_hashed_of(start, size as usize, piece as usize);
                    assert_eq!((here.0 as u32, here.1 as u32), shader, "start {start:#x} size {size:#x} piece {piece}");
                }
            }
        }
    }

    #[test]
    fn ranges_join_where_they_touch() {
        assert_eq!(joined(vec![(8, 12), (0, 4), (4, 6), (10, 20), (30, 31)]), [(0, 6), (8, 20), (30, 31)]);
        assert!(joined(Vec::new()).is_empty());
    }
}

/// Whether the copy-back of what shaders wrote runs on a thread of its own,
/// beside the submitting thread and outside the submission lock
/// (`VICTORY_RELAY=1` or `2`; off by default; not with kept snapshots,
/// [`keeps`]). `crate::host::relay` says what it does; here it changes
/// what a copy keeps:
///
/// - the ranges shaders may be writing are counted per submission
///   ([`Flights`]): a range two flights declared stays closed to refreshes
///   until both have been copied back;
/// - the merge of what the card wrote never stores into memory the card
///   may be writing ([`merge_piece`]): what it learns goes into title
///   memory and into the copy's reference (the snapshot, or the CPU's side
///   of a copy in the card's memory), under that reference's lock;
/// - what goes up to a copy in the card's memory is numbered
///   ([`card_dirty`]), so that a merge can tell the title's bytes the card
///   had not received from bytes the card wrote.
pub(crate) fn relay() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default (stage 2, `crate::host::relay_exact`); `VICTORY_RELAY=0`
    // turns it off, `=1` asks for the first stage.
    // The crate's own tests run without it unless they ask: several of
    // them look at title memory right after a submission, which the
    // relay's landing thread may still be writing.
    *ON.get_or_init(|| std::env::var("VICTORY_RELAY").map_or(!cfg!(test), |v| v == "1" || v == "2") && !keeps())
}

/// The submission being prepared (its number among those started): what
/// [`Shadow::writing`] counts a declared range for ([`Flights`]).
static PREPARED: AtomicU64 = AtomicU64::new(0);

/// A submission's preparing begins (`crate::host`, under the submission
/// lock).
pub(crate) fn preparing(number: u64) {
    PREPARED.store(number, Ordering::Relaxed);
}

/// With [`relay`]: the number of the last send of changed ranges to the
/// card (`crate::host`'s order of the queue) that every fetch still to be
/// merged came after. Notes of sends up to it are of no use any more.
static RELAY_FETCHED: AtomicU64 = AtomicU64::new(0);

/// A fetch sent after send `number` is the oldest one that may still be
/// merged ([`RELAY_FETCHED`]).
pub(crate) fn relay_fetched(number: u64) {
    RELAY_FETCHED.fetch_max(number, Ordering::AcqRel);
}

/// With [`relay`]: how many submissions that are not copied back yet
/// declared each range shaders may be writing (range, count, the last
/// submission that declared it).
///
/// Without it a range declared by two flights was one entry, and the end
/// of the first flight's copy-back removed it while the second was still
/// writing: the next refresh would have put title bytes over what the
/// second flight's shaders were writing.
#[derive(Default)]
struct Flights(std::collections::HashMap<(usize, usize), (u32, u64)>);

impl Flights {
    /// Submission `number` declares `range`: counted once for it, however
    /// often it declares it.
    fn declare(&mut self, range: (usize, usize), number: u64) {
        let f = self.0.entry(range).or_insert((0, number));
        if f.0 == 0 || f.1 != number {
            *f = (f.0 + 1, number);
        }
    }

    /// One submission that declared `ranges` (each once) is copied back:
    /// the ranges no other submission still holds, in order.
    fn done(&mut self, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut free = Vec::new();
        for range in ranges {
            match self.0.get_mut(range) {
                Some(f) if f.0 > 1 => f.0 -= 1,
                Some(_) => {
                    self.0.remove(range);
                    free.push(*range);
                }
                // Not counted (declared before anything counted): free.
                None => free.push(*range),
            }
        }
        free.sort_unstable();
        free
    }
}

/// The relay's merge of a stretch of a copy ([`relay`]). `now` is what the
/// card's memory holds, read once; `held` is the copy's reference for the
/// stretch (its snapshot, or the CPU's side of a copy in the card's
/// memory): what the card's memory held when it was last looked at;
/// `title` is title memory as just read. Every byte the card changed
/// (`now` differs from `held`) goes into `title` and into `held`; every
/// other byte of both stays as it is, so a byte the title wrote and the
/// card did not keeps the title's value. Whether `title` changed.
///
/// Nothing is stored into `now`'s source: the card may be writing it for a
/// later flight at this moment, and a store there, even of the value just
/// read, could undo that write. (The merge of a waited-for submission
/// stores every byte of a differing stretch back into the copy.)
fn merge_piece(now: &[u8], held: &mut [u8], title: &mut [u8]) -> bool {
    let mut differs = 0u8;
    for ((n, h), t) in now.iter().zip(held.iter_mut()).zip(title.iter_mut()) {
        let wrote = if *n != *h { 0xffu8 } else { 0 };
        let merged = (*t & !wrote) | (*n & wrote);
        differs |= merged ^ *t;
        *t = merged;
        *h = (*h & !wrote) | (*n & wrote);
    }
    differs != 0
}

/// `[from, to)` without the ranges of `skip`, in order.
fn outside(from: usize, to: usize, mut skip: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    skip.sort_unstable();
    let mut out = Vec::new();
    let mut at = from;
    for (a, b) in skip {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
    }
    if at < to {
        out.push((at, to));
    }
    out
}

/// Original subtraction, retained for small batches and degenerate spans.
fn snapshot_parts_pairwise(
    range: (usize, usize),
    pending: &[(usize, usize)],
    inside: impl Fn((usize, usize)) -> (usize, usize),
) -> Vec<(usize, usize)> {
    let mut parts = vec![range];
    for &span in pending {
        let (a, e) = inside(span);
        let mut rest = Vec::with_capacity(parts.len() + 1);
        for (from, to) in parts {
            if e <= from || a >= to {
                rest.push((from, to));
                continue;
            }
            if from < a {
                rest.push((from, a));
            }
            if e < to {
                rest.push((e, to));
            }
        }
        parts = rest;
        if parts.is_empty() {
            break;
        }
    }
    parts
}

/// Compute the uncovered snapshot intervals without repeatedly rebuilding
/// the remaining ranges. Keep the exact old boundaries for empty spans,
/// which can split an interval despite containing no bytes.
fn snapshot_parts(
    range: (usize, usize),
    pending: &[(usize, usize)],
    inside: impl Fn((usize, usize)) -> (usize, usize),
) -> Vec<(usize, usize)> {
    let (from, to) = range;
    if pending.len() < 32 || from >= to {
        return snapshot_parts_pairwise(range, pending, inside);
    }
    let mut skip = Vec::new();
    for &span in pending {
        let (a, b) = inside(span);
        if b <= from || a >= to {
            continue;
        }
        if a >= b {
            return snapshot_parts_pairwise(range, pending, inside);
        }
        if a <= from && b >= to {
            return Vec::new();
        }
        skip.push((a, b));
    }
    outside(from, to, skip)
}

#[cfg(test)]
mod snapshot_sweep_tests {
    use super::{snapshot_parts, snapshot_parts_pairwise};

    #[test]
    fn snapshot_sweep_matches_pairwise() {
        let mut seed = 123456789u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as usize
        };
        for count in [0, 1, 31, 32, 33, 128, 1024, 2800] {
            for _ in 0..32 {
                let pending: Vec<_> = (0..count).map(|_| {
                    let a = next() % 32768;
                    (a, a + 1 + next() % 256)
                }).collect();
                let inside = |(a, b): (usize, usize)| (a.clamp(32, 32700), b.clamp(32, 32700));
                let a = next() % 16000;
                let b = a + 1 + next() % 16000;
                let range = inside((a, b));
                assert_eq!(snapshot_parts(range, &pending, inside),
                    snapshot_parts_pairwise(range, &pending, inside));
            }
        }
        let identity = |r| r;
        let mut pending: Vec<_> = (0..2800).map(|i| (i * 8 + 2, i * 8 + 4)).collect();
        for range in [(0, 22400), (8, 16), (9, 9), (50000, 60000)] {
            assert_eq!(snapshot_parts(range, &pending, identity),
                snapshot_parts_pairwise(range, &pending, identity));
        }
        pending.push((5, 5));
        assert_eq!(snapshot_parts((0, 22400), &pending, identity),
            snapshot_parts_pairwise((0, 22400), &pending, identity));
        pending.push((0, 22400));
        assert!(snapshot_parts((0, 22400), &pending, identity).is_empty());
    }
}

#[cfg(test)]
mod relay_tests {
    use super::{Flights, changed_runs, merge_piece, outside};

    /// A range two flights declared is free only when both are done, in
    /// either order; a submission that declares it many times counts once.
    #[test]
    fn a_range_stays_closed_until_every_flight_that_declared_it_is_done() {
        let (a, b) = ((0x1000, 0x2000), (0x1800, 0x3000));
        let mut flights = Flights::default();
        for _ in 0..3 {
            flights.declare(a, 7);
        }
        flights.declare(b, 7);
        flights.declare(a, 8);
        // Flight 7 lands: `a` is still flight 8's, `b` was only flight 7's.
        assert_eq!(flights.done(&[a, b]), vec![b]);
        // Declared again meanwhile by a third.
        flights.declare(a, 9);
        assert_eq!(flights.done(&[a]), vec![]);
        assert_eq!(flights.done(&[a]), vec![a]);
        assert!(flights.0.is_empty());
        // The later flight first: the same.
        flights.declare(a, 1);
        flights.declare(a, 2);
        assert_eq!(flights.done(&[a]), vec![]);
        assert_eq!(flights.done(&[a]), vec![a]);
        // A range never counted is free at once.
        assert_eq!(flights.done(&[b]), vec![b]);
    }

    /// The merge moves exactly the bytes the card changed, into title
    /// memory and into the reference, and stores nothing else.
    #[test]
    fn the_merge_stores_only_what_the_card_changed() {
        let held0: Vec<u8> = (0..200u32).map(|i| (i * 5 + 1) as u8).collect();
        let mut now = held0.clone();
        for at in [0usize, 3, 4, 5, 64, 199] {
            now[at] ^= 0x33;
        }
        // The title wrote other bytes meanwhile, and one the card wrote too.
        let mut title = held0.clone();
        for at in [1usize, 5, 100] {
            title[at] = 0xee;
        }
        let title0 = title.clone();
        let mut held = held0.clone();
        assert!(merge_piece(&now, &mut held, &mut title));
        for at in 0..200 {
            if now[at] != held0[at] {
                assert_eq!((title[at], held[at]), (now[at], now[at]), "the card's byte at {at}");
            } else {
                assert_eq!((title[at], held[at]), (title0[at], held0[at]), "untouched at {at}");
            }
        }
        // Again with nothing new: nothing changes and nothing is reported.
        let (title1, held1) = (title.clone(), held.clone());
        assert!(!merge_piece(&now, &mut held, &mut title));
        assert_eq!((title, held), (title1, held1));
    }

    #[test]
    fn ranges_are_cut_out() {
        assert_eq!(outside(10, 50, vec![]), vec![(10, 50)]);
        assert_eq!(outside(10, 50, vec![(0, 10), (50, 60)]), vec![(10, 50)]);
        assert_eq!(outside(10, 50, vec![(30, 35), (0, 12), (34, 40), (48, 99)]), vec![(12, 30), (40, 48)]);
        assert_eq!(outside(10, 50, vec![(0, 99)]), vec![]);
    }

    /// A model of a copy in the PC's memory under the relay: the card
    /// writes `copy` directly; `snap` is the snapshot; `title` is title
    /// memory. Flight A and flight B declare overlapping ranges and both
    /// are in the air; the title's CPU writes in between and its bytes are
    /// put in beside the flights' (`merge_under_writes`: into the copy and
    /// the snapshot); A lands while B is still writing; then B lands.
    #[test]
    fn two_flights_overlapping_ranges_and_a_cpu_write_in_between() {
        const N: usize = 64;
        let base: Vec<u8> = (0..N as u32).map(|i| i as u8).collect();
        let (mut copy, mut title) = (base.clone(), base.clone());
        // A declares [0, 40), B declares [24, 64): each byte's snapshot is
        // taken when the first range that holds it is declared.
        let (a, b) = ((0usize, 40usize), (24usize, 64usize));
        let mut snap = base.clone();
        // The card runs A: writes 4..12 and 30..34.
        for at in (4..12).chain(30..34) {
            copy[at] = 0xa0;
        }
        // The title's CPU writes 8..10 (over A's bytes), 20 and 50, after
        // A's refresh: the next submission's preparing finds them against
        // the snapshot and puts them in, into the copy and the snapshot.
        for at in [8usize, 9, 20, 50] {
            title[at] = 0x77;
        }
        for (at, n) in changed_runs(&title, &snap) {
            copy[at..at + n].copy_from_slice(&title[at..at + n]);
            snap[at..at + n].copy_from_slice(&title[at..at + n]);
        }
        // The card starts B: it has written 32..36 so far, over A's 32..34.
        for at in 32..36 {
            copy[at] = 0xb0;
        }
        // A lands (B still on the card): its range is merged. The copy is
        // read once and not written.
        let seen = copy.clone();
        {
            let mut t = title[a.0..a.1].to_vec();
            assert!(merge_piece(&seen[a.0..a.1], &mut snap[a.0..a.1], &mut t));
            title[a.0..a.1].copy_from_slice(&t);
        }
        assert_eq!(copy, seen, "the merge stores nothing into the copy");
        // A's bytes are in title memory, except where the title wrote
        // after A's shaders did (8, 9: the title's); B's first bytes came
        // along; nothing of B's range beyond A's was touched.
        for at in (4..8).chain(10..12).chain(30..32) {
            assert_eq!(title[at], 0xa0, "A's byte at {at}");
        }
        assert_eq!((title[8], title[9], title[20], title[50]), (0x77, 0x77, 0x77, 0x77));
        for at in 32..36 {
            assert_eq!(title[at], 0xb0, "B's byte so far at {at}");
        }
        // The card finishes B: 36..44.
        for at in 36..44 {
            copy[at] = 0xb1;
        }
        // The title's CPU writes 40 after B's shader did: found against
        // the snapshot at the next preparing, which is before B lands.
        title[40] = 0x55;
        for (at, n) in changed_runs(&title[b.0..b.1], &snap[b.0..b.1]) {
            let at = at + b.0;
            copy[at..at + n].copy_from_slice(&title[at..at + n]);
            snap[at..at + n].copy_from_slice(&title[at..at + n]);
        }
        // B lands.
        let seen = copy.clone();
        {
            let mut t = title[b.0..b.1].to_vec();
            assert!(merge_piece(&seen[b.0..b.1], &mut snap[b.0..b.1], &mut t));
            title[b.0..b.1].copy_from_slice(&t);
        }
        // B's results are there, never replaced by A's older ones.
        for at in 32..36 {
            assert_eq!(title[at], 0xb0);
        }
        for at in (36..40).chain(41..44) {
            assert_eq!(title[at], 0xb1, "B's byte at {at}");
        }
        assert_eq!(title[40], 0x55, "the title wrote it last");
        // In the declared ranges the copy, the snapshot and title memory
        // now agree byte for byte: nothing is left to hand back, and
        // nothing was lost.
        assert_eq!(copy[a.0..b.1], title[a.0..b.1]);
        assert_eq!(snap[a.0..b.1], title[a.0..b.1]);
        // A third merge finds nothing.
        let mut t = title.clone();
        assert!(!merge_piece(&copy, &mut snap, &mut t));
    }

    /// A model of a copy in the card's memory under the relay: `card` is
    /// the card's side, `cpu` the CPU's side, `title` title memory. The
    /// title's changed bytes go into the CPU's side at once and up to the
    /// card with a later send; pieces fetched before that send must not
    /// take the card's older bytes there for something the card wrote.
    #[test]
    fn title_bytes_not_yet_on_the_card_are_not_taken_for_shader_writes() {
        const N: usize = 48;
        let base: Vec<u8> = (0..N as u32).map(|i| (i + 100) as u8).collect();
        let (mut card, mut cpu, mut title) = (base.clone(), base.clone(), base.clone());
        // Flight A's shaders write 10..14 on the card.
        for at in 10..14 {
            card[at] = 0xa0;
        }
        // The title's CPU writes 12 (over A's) and 30; the preparing of
        // the next submission puts both into the CPU's side and notes them
        // to go up (send 5). They are not on the card yet.
        title[12] = 0x77;
        title[30] = 0x78;
        let mut noted = Vec::new();
        for (at, n) in changed_runs(&title, &cpu) {
            cpu[at..at + n].copy_from_slice(&title[at..at + n]);
            noted.push((at, at + n, 5u64));
        }
        // A's pieces are fetched after send 4, before send 5: the fetch
        // holds A's bytes and the card's old bytes at 12 and 30.
        let fetched = card.clone();
        let fetched_after = 4u64;
        // Send 5 goes up behind it.
        for &(a, b, _) in &noted {
            card[a..b].copy_from_slice(&cpu[a..b]);
        }
        // The merge leaves out what went up after the fetch.
        let skip: Vec<(usize, usize)> = noted.iter().filter(|s| s.2 > fetched_after).map(|s| (s.0, s.1)).collect();
        let mut changed = false;
        for (a, b) in outside(0, N, skip) {
            let mut t = title[a..b].to_vec();
            changed |= merge_piece(&fetched[a..b], &mut cpu[a..b], &mut t);
            title[a..b].copy_from_slice(&t);
        }
        assert!(changed);
        // A's bytes arrived; the title's two writes stand, in title memory
        // and on both sides of the copy.
        for at in [10usize, 11, 13] {
            assert_eq!((title[at], cpu[at]), (0xa0, 0xa0));
        }
        assert_eq!((title[12], cpu[12], card[12]), (0x77, 0x77, 0x77));
        assert_eq!((title[30], cpu[30], card[30]), (0x78, 0x78, 0x78));
        assert_eq!(card, cpu);
        assert_eq!(card, title);
        // Without the leaving out, the card's old byte at 30 would have
        // been taken for a shader write and put over the title's.
        let mut wrong_title = title.clone();
        let mut wrong_cpu = cpu.clone();
        merge_piece(&fetched, &mut wrong_cpu, &mut wrong_title);
        assert_eq!(wrong_title[30], base[30]);
    }
}

/// What [`Shadow::unlike_beside_shader_writes`] found: the first byte (from
/// the range's start) of the title's that is not in the copy, how many such
/// bytes there are, and how many bytes were left out as the card's.
#[cfg(any(test, feature = "diagnostics"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Unlike {
    pub(crate) first: Option<usize>,
    pub(crate) missing: usize,
    pub(crate) card: usize,
}

/// `title` against `copy`, byte by byte. In `busy` (offsets: ranges shaders
/// of flights may be writing) a byte is the card's where it differs from the
/// copy's snapshot (`held`: offsets and the snapshot's bytes there), or where
/// no snapshot says; any other byte unlike title memory is missing from the
/// copy.
#[cfg(any(test, feature = "diagnostics"))]
fn unlike_beside(title: &[u8], copy: &[u8], busy: &[(usize, usize)], held: &[(usize, usize, &[u8])]) -> Unlike {
    let mut out = Unlike::default();
    for (i, (&t, &c)) in title.iter().zip(copy).enumerate() {
        let in_busy = busy.iter().any(|&(a, e)| a <= i && i < e);
        if in_busy {
            let mut known = false;
            let mut card = false;
            for &(a, e, snap) in held {
                if a <= i && i < e {
                    known = true;
                    card |= snap[i - a] != c;
                }
            }
            if card || !known {
                out.card += usize::from(card || t != c);
                continue;
            }
        }
        if t != c {
            out.first.get_or_insert(i);
            out.missing += 1;
        }
    }
    out
}

#[cfg(test)]
mod unlike_tests {
    use super::{Unlike, unlike_beside};

    /// Where shaders may be writing, a byte the card changed since the
    /// snapshot is the card's; one it did not change and the title did is
    /// missing from the copy, as anywhere else.
    #[test]
    fn title_bytes_missing_under_declared_writes_are_told_from_the_cards() {
        let snap = [1u8; 8];
        // Declared: 2..8. The card wrote 3; the title wrote 5 and 0, and
        // the copy has neither.
        let mut copy = [1u8; 8];
        copy[3] = 9;
        let mut title = [1u8; 8];
        title[3] = 1;
        title[5] = 7;
        title[0] = 4;
        let u = unlike_beside(&title, &copy, &[(2, 8)], &[(2, 8, &snap[2..8])]);
        assert_eq!(u, Unlike { first: Some(0), missing: 2, card: 1 });
        // No snapshot to say: the declared bytes are left out.
        let u = unlike_beside(&title, &copy, &[(2, 8)], &[]);
        assert_eq!(u, Unlike { first: Some(0), missing: 1, card: 2 });
        // Nothing declared: every byte is compared.
        assert_eq!(unlike_beside(&title, &copy, &[], &[]), Unlike { first: Some(0), missing: 3, card: 0 });
        assert_eq!(unlike_beside(&copy, &copy, &[], &[]), Unlike::default());
    }
}

/// Snapshot memory kept for reuse (already touched, so no page faults).
static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// An empty buffer with room for `n` bytes, from the pool if it has one
/// of about that size: a small copy's snapshot took the 174 MB buffer kept
/// for the big heap's, which then got another, until eight of them were
/// reserved (1.4 GB in run 24).
fn pooled(n: usize) -> Vec<u8> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let most = n.saturating_mul(4).max(1 << 20);
    let fit = pool
        .iter()
        .enumerate()
        .filter(|(_, v)| v.capacity() >= n && v.capacity() <= most)
        .min_by_key(|(_, v)| v.capacity())
        .map(|(i, _)| i);
    let mut v = match fit {
        Some(i) => pool.swap_remove(i),
        None => Vec::with_capacity(n),
    };
    v.clear();
    v
}

/// How many snapshot buffers are kept (`VICTORY_SNAPSHOT_POOL`; `8`: as
/// before).
///
/// A frame gives some 330 ranges of copies in the PC's memory to shaders, and
/// most are of copies of their own; with two or three frames in the air eight
/// buffers were the eight largest, and every other snapshot was memory fresh
/// from the kernel and given back to it: 11 % of the submitting thread in the
/// opening (profile cpu-1: `NtAllocateVirtualMemory` under
/// [`Shadow::writing`]), and the page faults of filling it.
fn snapshots_kept() -> usize {
    static MOST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_SNAPSHOT_POOL").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1024))
}

/// The most bytes of snapshot buffers kept (`VICTORY_SNAPSHOT_POOL_MB`, 512
/// as before), and what of them is kept with little commit left
/// (`crate::commit`): under its low line at most 64 MB, under its floor
/// none. The pool is the process's private memory, all of it committed
/// (each buffer has room for its copy's whole length), and kept only to
/// save the making and the page faults of the next snapshot.
fn snapshots_kept_bytes() -> (usize, bool) {
    static MB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let most = *MB.get_or_init(|| {
        std::env::var("VICTORY_SNAPSHOT_POOL_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(512) << 20
    });
    if crate::commit::pressed() {
        (0, false)
    } else if crate::commit::low() {
        (most.min(64 << 20), false)
    } else {
        (most, true)
    }
}

/// Under the commit floor (`crate::commit::valve`): the snapshot buffers kept
/// go ([`snapshots_kept_bytes`]).
pub(crate) fn trim_snapshots() {
    let gone = std::mem::take(&mut *POOL.lock().unwrap_or_else(|e| e.into_inner()));
    drop(gone);
}

/// Returns a snapshot buffer to the pool: at most [`snapshots_kept`] kept,
/// the largest, and of those the largest one and the next ones up to
/// [`snapshots_kept_bytes`] in all (the largest one whatever its size while
/// commit is not low).
fn give_back(v: Vec<u8>) {
    let (most, first) = snapshots_kept_bytes();
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.push(v);
    pool.sort_by_key(|v| std::cmp::Reverse(v.capacity()));
    let (mut kept, mut total) = (0, 0usize);
    for v in pool.iter().take(snapshots_kept()) {
        total = total.saturating_add(v.capacity());
        if (kept > 0 || !first) && total > most {
            break;
        }
        kept += 1;
    }
    // (Given back to the kernel without the lock: milliseconds.)
    let gone = pool.split_off(kept);
    drop(pool);
    drop(gone);
}

const NOT_WATCHED: u8 = 2;
/// Watched, not by the kernel but by the guards, when last asked about.
const GUARDED: u8 = 3;

// Fixed-size equality compiles to two SIMD comparisons on Windows x64.
// Only the first or last unequal chunk needs a byte-wise search.
const DIFF_CHUNK: usize = 32;

/// Where `a` and `b` first differ within their common length.
fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let len = a.len().min(b.len());
    let (a_chunks, a_tail) = a[..len].as_chunks::<DIFF_CHUNK>();
    let (b_chunks, b_tail) = b[..len].as_chunks::<DIFF_CHUNK>();
    let (offset, a, b) = match a_chunks.iter().zip(b_chunks).position(|(x, y)| x != y) {
        Some(i) => (i * DIFF_CHUNK, &a_chunks[i][..], &b_chunks[i][..]),
        None => (len - a_tail.len(), a_tail, b_tail),
    };
    a.iter().zip(b).position(|(x, y)| x != y).map(|i| offset + i)
}

/// Where `a` and `b` last differ within their common length.
fn last_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let len = a.len().min(b.len());
    let (a_chunks, a_tail) = a[..len].as_chunks::<DIFF_CHUNK>();
    let (b_chunks, b_tail) = b[..len].as_chunks::<DIFF_CHUNK>();
    if let Some(i) = a_tail.iter().zip(b_tail).rposition(|(x, y)| x != y) {
        return Some(len - a_tail.len() + i);
    }
    let chunk = a_chunks.iter().zip(b_chunks).rposition(|(x, y)| x != y)?;
    a_chunks[chunk]
        .iter()
        .zip(&b_chunks[chunk])
        .rposition(|(x, y)| x != y)
        .map(|i| chunk * DIFF_CHUNK + i)
}

#[cfg(test)]
mod difference_tests {
    use super::{first_difference, last_difference};

    /// The chunk searches agree with a byte-wise scan across chunk boundaries.
    #[test]
    fn differences_are_found_as_byte_by_byte() {
        let base: Vec<u8> = (0..98u32).map(|i| (i * 7 + 3) as u8).collect();
        for len in [0, 1, 31, 32, 33, 63, 64, 65, 97] {
            let a = &base[1..1 + len];
            let same = a.to_vec();
            assert_eq!(first_difference(&same, a), None);
            assert_eq!(last_difference(&same, a), None);
            for at in 0..len {
                for other in at..len {
                    let mut b = a.to_vec();
                    b[at] ^= 0x80;
                    b[other] ^= 0x01;
                    let first = a.iter().zip(&b).position(|(x, y)| x != y);
                    let last = a.iter().zip(&b).rposition(|(x, y)| x != y);
                    assert_eq!(first_difference(a, &b), first, "{len} {at} {other}");
                    assert_eq!(last_difference(a, &b), last, "{len} {at} {other}");
                }
            }
        }
    }

    #[test]
    fn differences_ignore_bytes_past_the_shorter_slice() {
        let a = [0; 65];
        let mut b = [0; 67];
        b[65] = 1;
        assert_eq!(first_difference(&a, &b), None);
        assert_eq!(last_difference(&b, &a), None);
        b[32] = 1;
        b[64] = 1;
        assert_eq!(first_difference(&b, &a), Some(32));
        assert_eq!(last_difference(&a, &b), Some(64));
    }
}

/// The unit shader writes are looked for and put back in.
const PIECE: usize = 64 << 10;

/// Calls `f` with `[from, to)` cut at multiples of [`PIECE`].
fn for_pieces_of(from: usize, to: usize, mut f: impl FnMut(usize, usize)) {
    let mut at = from;
    while at < to {
        let next = ((at / PIECE + 1) * PIECE).min(to);
        f(at, next);
        at = next;
    }
}

/// Diagnostics, since the last frame line: of the refreshes of copies that
/// ask what was written ([`Shadow::update_free`]), on all threads, the
/// nanoseconds of the asking (`crate::watch::writes`: the journal, the
/// runtime's table, the guards, the kernel), the nanoseconds of taking the
/// pages found stale, and how many askings.
#[cfg(feature = "diagnostics")]
static UPDATE_NS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// [`UPDATE_NS`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn update_split() -> [u64; 3] {
    std::array::from_fn(|i| UPDATE_NS[i].swap(0, Ordering::Relaxed))
}

/// Copies `len` bytes, on several threads if they are many: a snapshot of
/// the world's big heap is 100-170 MB per submission, 2-4 GB a frame, and
/// one thread copies some 8 GB/s.
///
/// # Safety
/// Both ranges are valid for `len` bytes and do not overlap.
unsafe fn copy_wide(src: *const u8, dst: *mut u8, len: usize) {
    const PER_THREAD: usize = 16 << 20;
    let threads = (len / PER_THREAD).clamp(1, 6);
    if threads == 1 {
        // SAFETY: the caller's.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
        return;
    }
    let (src, dst, each) = (src as usize, dst as usize, len.div_ceil(threads));
    std::thread::scope(|s| {
        for i in 0..threads {
            let at = (i * each).min(len);
            let n = each.min(len - at);
            s.spawn(move || {
                // SAFETY: a part of the caller's ranges.
                unsafe { std::ptr::copy_nonoverlapping((src + at) as *const u8, (dst + at) as *mut u8, n) };
            });
        }
    });
}

/// Whether the snapshots of a submission's shader-written ranges, and the
/// compare that finds what the shaders wrote, run on several threads
/// across ranges (`VICTORY_WIDE_BACK=1`; off by default).
///
/// Both ran range by range on the submitting thread, a range on several
/// threads only if it was 16 MiB or more. The ranges left on the CPU's side
/// since the big buffers went to the card are small and many: in run 86,
/// 7,024 declared ranges a frame, 375 MB of them compared after the card
/// ran in 563 pieces of work, none of 16 MiB: 51 ms a frame of snapshots
/// and 35 ms of comparing, one thread, bound by one core's memory speed.
///
/// With the switch a submission's snapshots are noted as it is prepared
/// and taken together when its refreshes are done, just before it goes to
/// the card ([`take_snapshots`]), and the compares of everything declared
/// run together after the card ([`find_all`]), both cut into pieces of
/// work of about 1 MiB for a few threads that are kept ([`wide`]). The
/// bytes taken and the bytes compared are the same ones: a range's bytes
/// cannot change between the moment it is declared and the end of the
/// preparing (a declared range is left alone by every refresh, the title's
/// own copies write title memory and not the copy, and the card runs the
/// lists only afterwards).
pub(crate) fn wide_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default; `VICTORY_WIDE_BACK=0` turns it off.
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_BACK").is_none_or(|v| v != "0"))
}

pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// Atomic completion latch for a [`wide_spawn`] batch: workers decrement `rem`
/// lock-free and only acquire `lock` to signal `done` on the final job.
struct Latch {
    rem: std::sync::atomic::AtomicUsize,
    lock: Mutex<()>,
    done: std::sync::Condvar,
}

impl Latch {
    fn new(count: usize) -> Self {
        Self {
            rem: std::sync::atomic::AtomicUsize::new(count),
            lock: Mutex::new(()),
            done: std::sync::Condvar::new(),
        }
    }

    fn complete(&self) {
        if self.rem.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.done.notify_all();
        }
    }

    fn wait(&self) {
        spin(|| self.rem.load(Ordering::Acquire) == 0);
        if self.rem.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.rem.load(Ordering::Acquire) > 0 {
            g = self.done.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// [`Latch::wait`], `most` at most: whether all are done.
    fn wait_for(&self, most: std::time::Duration) -> bool {
        if self.rem.load(Ordering::Acquire) == 0 {
            return true;
        }
        let deadline = std::time::Instant::now() + most;
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.rem.load(Ordering::Acquire) > 0 {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            g = self.done.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}

/// `VICTORY_WIDE_LANE_LAST=1` (off by default): a thread that spreads work
/// over the kept threads and waits for it (the submitting lane, as a rule)
/// runs only the last job of it itself ([`wide`], [`wide_each`]) and leaves
/// the rest to the kept threads, instead of taking queued jobs until none is
/// left. It takes a queued job after all only when the kept threads take
/// none for [`STALL`] (all busy with other work, or held up): never stuck
/// behind them. Who runs a job does not change the job.
fn lane_last() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_LANE_LAST").is_some_and(|v| v == "1"))
}

/// With [`lane_last`]: how long the waiting thread lets the kept threads
/// take no job off the queue before it takes one itself.
const STALL: std::time::Duration = std::time::Duration::from_micros(250);

thread_local! {
    /// Whether this thread is one of the kept threads ([`workers`]).
    static KEPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether this thread is the submitting lane ("victory-submit").
    static LANE: bool = std::thread::current().name() == Some("victory-submit");
}

/// Since the last line ([`wide_line`]): jobs of a waiting thread run by the
/// kept threads; run by the thread waiting for them (its own last job, or
/// taken off the queue), and of those on the lane; of those, taken after all
/// under [`lane_last`] (the kept threads took none for [`STALL`]); and
/// nanoseconds the waiting threads waited for the kept threads, all of them
/// and the lane.
static WIDE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const W_KEPT: usize = 0;
const W_WAITER: usize = 1;
const W_LANE: usize = 2;
const W_STALLED: usize = 3;
const W_WAIT_NS: usize = 4;
const W_LANE_WAIT_NS: usize = 5;

/// A job run by the thread that waits for it ([`WIDE`]).
fn ran_waiting() {
    WIDE[W_WAITER].fetch_add(1, Ordering::Relaxed);
    if LANE.with(|l| *l) {
        WIDE[W_LANE].fetch_add(1, Ordering::Relaxed);
    }
}

/// `ns` waited for the kept threads by the waiting thread ([`WIDE`]).
fn waited_for_kept(ns: u64) {
    WIDE[W_WAIT_NS].fetch_add(ns, Ordering::Relaxed);
    if LANE.with(|l| *l) {
        WIDE[W_LANE_WAIT_NS].fetch_add(ns, Ordering::Relaxed);
    }
}

/// For the frame-rate line, per frame: who ran the jobs spread over the kept
/// threads, and the waiting threads' waits for them ([`WIDE`]). Said with
/// [`lane_last`] off too.
pub(crate) fn wide_line(frames: f64) {
    let w: Vec<u64> = WIDE.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
    let per = |n: u64| n as f64 / frames;
    tracing::info!(
        "work spread over the {} kept threads per frame (VICTORY_WIDE_LANE_LAST={}): jobs run by the kept threads {:.1}, by the \
         thread waiting for them {:.1} (on the lane, victory-submit, {:.1}; taken off the queue after all, the kept threads \
         taking none for {} us, {:.1}); waited for the kept threads by the waiting threads {:.2} ms (the lane {:.2} ms)",
        wide_threads(),
        u8::from(lane_last()),
        per(w[W_KEPT]),
        per(w[W_WAITER]),
        per(w[W_LANE]),
        STALL.as_micros(),
        per(w[W_STALLED]),
        per(w[W_WAIT_NS]) / 1e6,
        per(w[W_LANE_WAIT_NS]) / 1e6,
    );
}

/// Threads kept for [`wide`]: what they are to do, and the word that there
/// is something.
struct Workers {
    jobs: Mutex<std::collections::VecDeque<(Job, Arc<Latch>)>>,
    more: std::sync::Condvar,
    /// How many jobs there are, for [`spin`].
    there: std::sync::atomic::AtomicUsize,
    /// Jobs nobody waits for ([`wide_later`]): taken by the kept threads only
    /// when `jobs` is empty, never by a thread that waits for its own jobs
    /// ([`Spawned::wait`]), and at most [`later_at_once`] at a time. Locked
    /// inside `jobs`' lock, never the other way.
    later: Mutex<std::collections::VecDeque<Job>>,
    /// How many are in `later`, and how many of them are being run.
    later_queued: std::sync::atomic::AtomicUsize,
    later_running: std::sync::atomic::AtomicUsize,
}

impl Workers {
    /// A job of `later`, if there is one and fewer than [`later_at_once`] of
    /// them are being run. Called with `jobs`' lock held.
    fn take_later(&self) -> Option<Job> {
        if self.later_queued.load(Ordering::Acquire) == 0 {
            return None;
        }
        if self.later_running.fetch_add(1, Ordering::AcqRel) >= later_at_once() {
            self.later_running.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        let job = self.later.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match job {
            Some(job) => {
                self.later_queued.fetch_sub(1, Ordering::AcqRel);
                Some(job)
            }
            None => {
                self.later_running.fetch_sub(1, Ordering::AcqRel);
                None
            }
        }
    }

    /// A job of `later` is done: another kept thread may take the next.
    fn later_done(&self) {
        self.later_running.fetch_sub(1, Ordering::AcqRel);
        if self.later_queued.load(Ordering::Acquire) > 0 {
            // (Under `jobs`' lock: a thread that found the most running
            // before this is waiting by now, and is told.)
            let _jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            self.more.notify_one();
        }
    }
}

/// How many jobs of [`wide_later`] the kept threads run at once: half of
/// them, at least one. The others stay free for the submitting thread's own
/// work (its refreshes, snapshots and compares), which comes first anyway.
fn later_at_once() -> usize {
    (wide_threads() / 2).max(1)
}

/// [`later_at_once`], for work handed out by [`wide_later`] elsewhere.
pub(crate) fn later_threads() -> usize {
    later_at_once()
}

/// How many jobs [`wide_later`] keeps waiting at most: two for each kept
/// thread. A burst past that is not handed over ([`copy_ahead`] then leaves
/// the copy to the refresh at preparing, as without it).
fn later_most() -> usize {
    2 * wide_threads()
}

/// Hands `job` to the kept threads, to run when they have nothing of a
/// waiting thread's to do ([`Workers::later`]), and returns at once; nobody
/// waits for it. `false` (and the job not taken) when [`later_most`] jobs are
/// waiting already.
pub(crate) fn wide_later(job: Job) -> bool {
    let workers = workers();
    if workers.later_queued.fetch_add(1, Ordering::AcqRel) >= later_most() {
        workers.later_queued.fetch_sub(1, Ordering::AcqRel);
        return false;
    }
    workers.later.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
    // (Under `jobs`' lock: a thread that looked before the job was there is
    // waiting by now, and is told.)
    let _jobs = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
    workers.more.notify_one();
    true
}

/// Waits awake until `there` says so, `VICTORY_WIDE_SPIN` microseconds at
/// most (0, the default: not at all): asleep, a thread is woken in 50 us and
/// more, 95 times a frame.
fn spin(there: impl Fn() -> bool) {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| std::env::var("VICTORY_WIDE_SPIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    if most == 0 {
        return;
    }
    // At most a few spin at once (`VICTORY_WIDE_SPINNERS`, 2): they take the
    // next job at once and the others are woken behind them. All six spun
    // up to `most` after every round, some 95 times a frame: a profile while
    // driving had the helpers at a third of the translating threads' CPU,
    // on the fast cores the submitting thread runs on.
    static SPINNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static SPINNERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let spinners = *SPINNERS.get_or_init(|| std::env::var("VICTORY_WIDE_SPINNERS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2));
    if SPINNING.fetch_add(1, Ordering::AcqRel) >= spinners {
        SPINNING.fetch_sub(1, Ordering::AcqRel);
        return;
    }
    let began = std::time::Instant::now();
    while !there() && (began.elapsed().as_micros() as u64) < most {
        for _ in 0..64 {
            std::hint::spin_loop();
        }
    }
    SPINNING.fetch_sub(1, Ordering::AcqRel);
}

/// How many threads are kept for [`wide`]: a quarter of the logical
/// processors, 2 to 6 (6 on a 16-core part with SMT), or
/// `VICTORY_WIDE_THREADS=<n>` (1 to 31). They are shared by a submission's
/// refreshes, the plan made beside it, the snapshots and the compares after
/// the card, and are kept on the fast cores with the submitting thread.
fn wide_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        wide_threads_for(
            std::env::var("VICTORY_WIDE_THREADS").ok().as_deref(),
            std::thread::available_parallelism().ok().map(|n| n.get()),
        )
    })
}

/// [`wide_threads`], for the frame lines.
#[cfg(feature = "diagnostics")]
pub(crate) fn kept_threads() -> usize {
    wide_threads()
}

fn wide_threads_for(setting: Option<&str>, logical: Option<usize>) -> usize {
    match setting.and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0) {
        Some(n) => n.min(31),
        None => logical.map_or(4, |n| n / 4).clamp(2, 6),
    }
}

fn workers() -> &'static Workers {
    static WORKERS: std::sync::OnceLock<Workers> = std::sync::OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let workers = WORKERS.get_or_init(|| Workers {
        jobs: Mutex::new(std::collections::VecDeque::new()),
        more: std::sync::Condvar::new(),
        there: std::sync::atomic::AtomicUsize::new(0),
        later: Mutex::new(std::collections::VecDeque::new()),
        later_queued: std::sync::atomic::AtomicUsize::new(0),
        later_running: std::sync::atomic::AtomicUsize::new(0),
    });
    STARTED.call_once(|| {
        for i in 0..wide_threads() {
            let _ = std::thread::Builder::new().name(format!("victory-wide-{i}")).spawn(move || {
                crate::cores::keep_helper_on_fast_cores("victory-wide");
                KEPT.with(|k| k.set(true));
                let workers = WORKERS.get().expect("made above");
                loop {
                    let (job, latch) = {
                        // A little while awake first: the next work comes
                        // within microseconds more often than not.
                        spin(|| workers.there.load(Ordering::Acquire) > 0);
                        let mut jobs = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(item) = jobs.pop_front() {
                                workers.there.fetch_sub(1, Ordering::AcqRel);
                                break (item.0, Some(item.1));
                            }
                            // Nothing of a waiting thread's: a job nobody
                            // waits for ([`wide_later`]), if any.
                            if let Some(job) = workers.take_later() {
                                break (job, None);
                            }
                            jobs = workers.more.wait(jobs).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let _working = crate::timeline::span("a job for another thread");
                    job();
                    match latch {
                        Some(latch) => {
                            WIDE[W_KEPT].fetch_add(1, Ordering::Relaxed);
                            latch.complete();
                        }
                        None => workers.later_done(),
                    }
                }
            });
        }
    });
    workers
}

/// Runs `jobs` on the kept threads and on this one, and returns when all
/// of them are done. The jobs copy and compare memory; they do not panic.
fn wide(mut jobs: Vec<Job>) {
    if jobs.len() < 2 {
        for job in jobs {
            job();
            ran_waiting();
        }
        return;
    }
    let _wide = crate::timeline::span("work spread over threads");
    // `VICTORY_WIDE_LANE_LAST=1`: the last job here, the rest to the kept
    // threads (a kept thread's own spreading as without).
    if lane_last() && !KEPT.with(std::cell::Cell::get) {
        let last = jobs.pop().expect("two jobs at least");
        let spawned = wide_spawn(jobs);
        last();
        ran_waiting();
        spawned.wait();
        return;
    }
    wide_spawn(jobs).wait();
}

/// Jobs handed to the kept threads ([`wide_spawn`]) and not waited for
/// yet; waited for when dropped.
pub(crate) struct Spawned {
    left: Option<Arc<Latch>>,
}

/// Hands `jobs` to the kept threads and returns at once. [`Spawned::wait`]
/// (or its drop) does what is still queued on the waiting thread, then waits
/// for the rest: what the jobs borrow must outlive that.
pub(crate) fn wide_spawn(jobs: Vec<Job>) -> Spawned {
    let count = jobs.len();
    if count == 0 {
        return Spawned { left: None };
    }
    let workers = workers();
    let left = Arc::new(Latch::new(count));
    {
        let mut queue = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for job in jobs {
            workers.there.fetch_add(1, Ordering::AcqRel);
            queue.push_back((job, left.clone()));
        }
    }
    if count >= wide_threads() {
        workers.more.notify_all();
    } else {
        for _ in 0..count {
            workers.more.notify_one();
        }
    }
    Spawned { left: Some(left) }
}

impl Spawned {
    /// Takes jobs off the queue (these or others) until it is empty, then
    /// waits for those other threads are doing.
    pub(crate) fn wait(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        let Some(left) = self.left.take() else {
            return;
        };
        let workers = workers();
        if lane_last() && !KEPT.with(std::cell::Cell::get) {
            Self::finish_waiting(&left, workers);
            return;
        }
        // (`VICTORY_COPY_CENSUS`: what of the wait went to other spreads'
        // jobs, and to waiting.)
        let counted = census() != 0;
        loop {
            let item = workers.jobs.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            match item {
                Some((job, latch)) => {
                    workers.there.fetch_sub(1, Ordering::AcqRel);
                    let foreign = (counted && !Arc::ptr_eq(&latch, &left)).then(|| (std::time::Instant::now(), wide_spent()));
                    job();
                    if let Some((began, was)) = foreign {
                        // (What the job's own spreads counted on this thread
                        // is in its time already: counted once.)
                        WIDE_SPENT.with(|c| c.set(was));
                        wide_spend(0, began.elapsed().as_nanos() as u64);
                    }
                    ran_waiting();
                    latch.complete();
                }
                None => break,
            }
        }
        let waiting = std::time::Instant::now();
        left.wait();
        let waited = waiting.elapsed().as_nanos() as u64;
        if counted {
            wide_spend(1, waited);
        }
        waited_for_kept(waited);
    }

    /// [`Spawned::finish`] with [`lane_last`]: waits for the kept threads,
    /// and takes a queued job (these or others) only when they took none off
    /// the queue for [`STALL`].
    fn finish_waiting(left: &Latch, workers: &Workers) {
        spin(|| left.rem.load(Ordering::Acquire) == 0);
        let mut there = workers.there.load(Ordering::Acquire);
        let mut waited = 0u64;
        loop {
            let waiting = std::time::Instant::now();
            let done = left.wait_for(STALL);
            waited += waiting.elapsed().as_nanos() as u64;
            if done {
                break;
            }
            let now = workers.there.load(Ordering::Acquire);
            if now == 0 || now < there {
                // Nothing queued (the rest is under way), or the kept
                // threads are taking jobs: wait on.
                there = now;
                continue;
            }
            let item = workers.jobs.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            if let Some((job, latch)) = item {
                workers.there.fetch_sub(1, Ordering::AcqRel);
                job();
                ran_waiting();
                WIDE[W_STALLED].fetch_add(1, Ordering::Relaxed);
                latch.complete();
            }
            there = workers.there.load(Ordering::Acquire);
        }
        waited_for_kept(waited);
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        self.finish();
    }
}

/// [`wide`], for the host's own work on host copies (a submission's
/// refreshes, the merge of what shaders wrote to card copies).
pub(crate) fn wide_run(jobs: Vec<Box<dyn FnOnce() + Send>>) {
    wide(jobs);
}

/// Calls `work` with every number under `n`, on the kept threads and on
/// this one, the next number to whichever is free: for thousands of small
/// pieces of work, where a job each ([`wide`]) is mostly the jobs' queue.
pub(crate) fn wide_each(n: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = Arc::new(work);
    // `VICTORY_WIDE_LANE_LAST=1`: the last number on this thread, the
    // others on the kept threads (taken there in order, as without).
    if n >= 2 && lane_last() && !KEPT.with(std::cell::Cell::get) {
        let rest = n - 1;
        let jobs: Vec<Job> = (0..wide_threads().min(rest))
            .map(|_| {
                let (next, work) = (next.clone(), work.clone());
                Box::new(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= rest {
                            break;
                        }
                        work(i);
                    }
                }) as Job
            })
            .collect();
        let _wide = crate::timeline::span("work spread over threads");
        let spawned = wide_spawn(jobs);
        work(rest);
        ran_waiting();
        spawned.wait();
        return;
    }
    let threads = (wide_threads() + 1).min(n);
    let jobs = (0..threads)
        .map(|_| {
            let (next, work) = (next.clone(), work.clone());
            Box::new(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    work(i);
                }
            }) as Job
        })
        .collect();
    wide(jobs);
}

/// About this many bytes to a piece of work for [`wide`].
const WIDE_JOB: usize = 1 << 20;

/// With [`wide_back`]: the snapshots noted while a submission is prepared
/// (from, to, bytes), taken by [`take_snapshots`].
static SNAPS: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// With [`wide_back`], when a submission's refreshes are done and before
/// its lists go to the card: takes the snapshots [`Shadow::writing`] noted.
/// Nothing to do without the switch.
pub(crate) fn take_snapshots() {
    let snaps = std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner()));
    if snaps.is_empty() {
        return;
    }
    // Pieces small enough for every thread to have some: a submission's
    // snapshots are under a megabyte most of the time, one piece of
    // [`WIDE_JOB`] that the submitting thread copied alone (1.4 ms a frame,
    // 15 MB, run 102650). `VICTORY_SNAP_PIECES=0`: pieces of [`WIDE_JOB`].
    static SMALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let piece = if *SMALL.get_or_init(|| std::env::var_os("VICTORY_SNAP_PIECES").is_none_or(|v| v != "0")) {
        let bytes: usize = snaps.iter().map(|s| s.2).sum();
        bytes.div_ceil(wide_threads() + 1).next_multiple_of(PIECE).clamp(PIECE, WIDE_JOB)
    } else {
        WIDE_JOB
    };
    wide(copy_jobs_of(snaps, piece));
}

/// `copies` (from, to, bytes) as pieces of work of about [`WIDE_JOB`]
/// bytes each: long ones cut, short ones together.
fn copy_jobs(copies: Vec<(usize, usize, usize)>) -> Vec<Job> {
    copy_jobs_of(copies, WIDE_JOB)
}

/// [`copy_jobs`], pieces of about `piece` bytes.
fn copy_jobs_of(copies: Vec<(usize, usize, usize)>, piece: usize) -> Vec<Job> {
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<(usize, usize, usize)> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<(usize, usize, usize)>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if !group.is_empty() {
            jobs.push(Box::new(move || {
                for (src, dst, len) in group {
                    // SAFETY: the caller's ranges: a host copy's mapping and
                    // its snapshot, which do not overlap.
                    unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) };
                }
            }));
        }
    };
    for (src, dst, len) in copies {
        let mut at = 0;
        while at < len {
            let n = (piece - bytes).min(len - at);
            group.push((src + at, dst + at, n));
            at += n;
            bytes += n;
            if bytes >= piece {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    jobs
}

/// With [`wide_back`]: for each of `work` (a copy not in the card's memory
/// and a range `[address, end)` its shaders may have written, declared and
/// not yet done), the 64 KiB pieces that differ from the snapshot, as
/// [`Shadow::copy_back_with`] takes them; found on several threads.
pub(crate) fn find_all(work: &[(Arc<Shadow>, usize, usize)]) -> Vec<Vec<(usize, usize)>> {
    let scans = work
        .iter()
        .map(|(shadow, address, end)| {
            let (from, to) = shadow.inside(*address, end.saturating_sub(*address));
            // The snapshot's memory stays until the range is done with
            // (`copy_back_done`), which comes after this.
            match shadow.before.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                Some(before) => (shadow.data as usize, before.as_ptr() as usize, shadow.start as usize, from, to),
                None => (0, 0, 0, 0, 0),
            }
        })
        .collect();
    find_pieces(scans)
}

/// For each of `scans` (where a copy's bytes are, where its snapshot's
/// are, the title address the copy starts at, offsets from and to): the
/// 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
/// [`Shadow::differing`] cuts them) of `[from, to)` whose bytes differ, as
/// (offset, bytes) in order. On several threads ([`wide`]), in pieces of
/// work of about [`WIDE_JOB`] bytes that hold whole pieces.
fn find_pieces(scans: Vec<(usize, usize, usize, usize, usize)>) -> Vec<Vec<(usize, usize)>> {
    // What a job finds: (which scan, its place among that scan's jobs, the
    // pieces).
    type Found = Vec<(usize, usize, Vec<(usize, usize)>)>;
    // A job's part of a scan: the scan, then which and place.
    type Part = (usize, usize, usize, usize, usize, usize, usize);
    let found: Arc<Mutex<Found>> = Arc::default();
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<Part> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<Part>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if group.is_empty() {
            return;
        }
        let found = found.clone();
        jobs.push(Box::new(move || {
            let mut mine: Found = Vec::with_capacity(group.len());
            for (data, before, start, from, to, which, place) in group {
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    // SAFETY: inside the copy's mapping and its snapshot
                    // (which holds the copy's bytes at the copy's offsets);
                    // nothing writes either while a submission's results
                    // are compared.
                    let (now, old) = unsafe {
                        (
                            std::slice::from_raw_parts((data + at) as *const u8, n),
                            std::slice::from_raw_parts((before + at) as *const u8, n),
                        )
                    };
                    if now != old {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                mine.push((which, place, pieces));
            }
            found.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
        }));
    };
    let count = scans.len();
    for (which, (data, before, start, from, to)) in scans.into_iter().enumerate() {
        let (mut at, mut place) = (from, 0);
        while at < to {
            // Cut where pieces end, so that every job sees whole pieces.
            let room = (WIDE_JOB - bytes).max(PIECE);
            let mut next = (at + room).min(to);
            if next < to {
                next -= (start + next) % PIECE;
                if next <= at {
                    next = (at + PIECE - (start + at) % PIECE).min(to);
                }
            }
            group.push((data, before, start, at, next, which, place));
            bytes += next - at;
            place += 1;
            at = next;
            if bytes >= WIDE_JOB {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    wide(jobs);
    let mut found = std::mem::take(&mut *found.lock().unwrap_or_else(|e| e.into_inner()));
    found.sort_unstable_by_key(|f| (f.0, f.1));
    let mut out = vec![Vec::new(); count];
    for (which, _, pieces) in found {
        out[which].extend(pieces);
    }
    out
}

/// Since the last frame-rate line, of the shader-written ranges looked for
/// on the CPU (copies not in the card's memory): bytes snapshotted in
/// windows outside buffers and in title buffers' copies; bytes compared in
/// windows, in buffers' copies, and of those in copies of 1 MiB or more;
/// ranges compared in windows and in buffers' copies.
static BACK_CLASS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Since the last frame-rate line, what refreshes copied ([`Shadow::update`]),
/// bytes and microseconds (the threads' sum) of each kind: copies in the
/// card's memory (their CPU side), title buffers' copies in the PC's
/// memory, windows outside buffers; then of the last two those that could
/// be title memory in place instead (`VICTORY_INPLACE`): never given to
/// shaders to write, not view memory. Then (`crate::inplace`'s told
/// writes) the declared ranges of title memory in place whose pages were
/// noted written at landing, bytes and ranges.
static KINDS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Whether a page a refresh holds in part is left as it is when the part
/// asked for lies within the part a refresh took last and the journal has
/// no write in it since the asking that took it (`VICTORY_PART_TAKEN`; on by
/// default, `0`: taken at every refresh, as before round 14). The rule is
/// `copied`'s for whole pages ([`Shadow::copy_stale`]). Counted either way
/// ([`PARTS_AS_IT_WAS`]).
pub(crate) fn part_taken_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PART_TAKEN").is_none_or(|v| v != "0"))
}

/// The 4 KiB parts of 64 KiB page `page` that `[lo, hi)` (within it, not
/// empty) meets, a bit each.
fn parts_mask(page: usize, lo: usize, hi: usize) -> u16 {
    const PART: usize = PAGE / 16;
    let (first, last) = ((lo - page * PAGE) / PART, (hi - 1 - page * PAGE) / PART);
    (first..=last).fold(0u16, |mask, k| mask | 1 << k)
}

/// Since the last frame-rate line, parts of pages a refresh held in part
/// that were as a refresh had taken them ([`part_taken_on`]: not taken
/// again; off: taken again all the same), parts and bytes, by the kind of
/// copy: copies whose memory the card owns in part (`crate::cardall`),
/// other copies in the card's memory, title buffers' copies in the PC's
/// memory, windows outside buffers.
static PARTS_AS_IT_WAS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// The most ranges taken whole a copy remembers ([`taken_views`]).
const TAKEN_VIEWS_MOST: usize = 16;

/// `VICTORY_TAKEN_VIEWS=<n>` (2 by default, as before; 2 to 16): how many
/// ranges taken whole a copy remembers (`Shadow::ranged`): a page a range
/// holds in part is said unchanged only through them. Two were the last
/// and the longest; heap buffer views end in the middle of pages, thousands
/// a copy (xmem #368 kept 16). Hits and misses on the copies line.
fn taken_views() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| taken_views_of(std::env::var("VICTORY_TAKEN_VIEWS").ok().as_deref()))
}

/// [`taken_views`]' value.
fn taken_views_of(value: Option<&str>) -> usize {
    value.and_then(|v| v.trim().parse::<usize>().ok()).map_or(2, |n| n.clamp(2, TAKEN_VIEWS_MOST))
}

/// Of `slots` (the first [`taken_views`] of a copy's, slot 1 the longest
/// range's), the one a new last range `[from, to)` goes into: the one that
/// holds it already, else the oldest (the least asking) other than slot 1.
fn recent_slot(slots: &[(usize, usize, u64)], from: usize, to: usize) -> usize {
    let others = || slots.iter().enumerate().filter(|&(i, _)| i != 1);
    others()
        .find(|(_, s)| s.0 == from && s.1 == to)
        .or_else(|| others().min_by_key(|(_, s)| s.2))
        .map_or(0, |(i, _)| i)
}

/// Asks of the ranges taken whole (`Shadow::ranged`) that found one holding
/// the range asked about, and that found none, since the last line.
static TAKEN_VIEW_ASKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A hit (`hit`) or a miss of `Shadow::ranged`, counted on the thread and
/// added to [`TAKEN_VIEW_ASKS`] every 256 (no shared line written each ask).
fn count_taken_view(hit: bool) {
    thread_local! {
        static HERE: std::cell::Cell<[u32; 2]> = const { std::cell::Cell::new([0; 2]) };
    }
    HERE.with(|c| {
        let mut n = c.get();
        n[usize::from(!hit)] += 1;
        if n[0] + n[1] >= 256 {
            TAKEN_VIEW_ASKS[0].fetch_add(u64::from(n[0]), Ordering::Relaxed);
            TAKEN_VIEW_ASKS[1].fetch_add(u64::from(n[1]), Ordering::Relaxed);
            n = [0; 2];
        }
        c.set(n);
    });
}

/// Title memory in place that shaders wrote (`crate::inplace`, told
/// writes): `[at, at + len)` of each was noted written once the card had
/// run them, so that other copies of it and textures in it take it again.
pub(crate) fn in_place_written(spans: &[(usize, usize)]) {
    let spans: Vec<(usize, usize)> = spans.iter().copied().filter(|s| s.1 > 0).collect();
    if spans.is_empty() {
        return;
    }
    let pages: Vec<usize> = {
        let mut pages: Vec<usize> = spans.iter().flat_map(|&(at, len)| at / 4096..(at + len).div_ceil(4096)).collect();
        pages.sort_unstable();
        pages.dedup();
        pages
    };
    crate::watch::landed_beside(&pages, &spans);
    KINDS[8].fetch_add(spans.iter().map(|s| s.1 as u64).sum(), Ordering::Relaxed);
    KINDS[9].fetch_add(spans.len() as u64, Ordering::Relaxed);
}

/// For the frame-rate line: what refreshes copied, by kind, and what of it
/// could be in place (per frame); and how many refreshes that copied
/// nothing were said so quickly (`crate::watch::nothing_new_quick`).
pub(crate) fn kinds_line(frames: f64) {
    let k: Vec<f64> = KINDS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let (quick, walked) = crate::watch::quick_counts();
    let soft = crate::watch::soft_known_counts().map(|n| n as f64 / frames);
    let mb = |v: f64| v / (1 << 20) as f64;
    let ms = |v: f64| v / 1000.0;
    tracing::info!(
        "copies by kind per frame (threads' sum): in the card's memory {:.1} MB {:.2} ms, title buffers in the PC's memory {:.1} MB \
         {:.2} ms, windows outside buffers {:.1} MB {:.2} ms; of the last two {:.1} MB {:.2} ms could be in place (never written by \
         shaders, not view memory: VICTORY_INPLACE={}); title memory in place written by shaders, noted at landing: {:.1} MB in {:.1} \
         ranges; refreshes found to copy nothing: {:.0} said at once, {:.0} walked page by page (VICTORY_QUICK_CLEAN); of ranges the runtime's          table shows in part, {:.0} known by their bits (VICTORY_SOFT_KNOWN) and {:.0} asked about: {:.0} too long, {:.0} with a table \
         page not settled, {:.0} with another block not known by its bit, {:.0} noted after, {:.0} stamped after; {}; {}; {}",
        mb(k[0]),
        ms(k[1]),
        mb(k[2]),
        ms(k[3]),
        mb(k[4]),
        ms(k[5]),
        mb(k[6]),
        ms(k[7]),
        crate::inplace::level(),
        mb(k[8]),
        k[9],
        quick as f64 / frames,
        walked as f64 / frames,
        soft[0],
        soft[1..].iter().sum::<f64>(),
        soft[1],
        soft[2],
        soft[3],
        soft[4],
        soft[5],
        crate::host::made::line_part(frames),
        window_pool_text(frames),
        crate::host::upool::text(frames),
    );
    // Parts of pages held in part that were as taken: per frame, and the
    // copy time they stand for at this line's own rate of their kind.
    let p: Vec<f64> = PARTS_AS_IT_WAS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if p.iter().any(|&v| v > 0.0) {
        // (Microseconds a byte of each kind: card, PC buffers, windows.)
        let rate = |b: f64, us: f64| if b > 0.0 { us / b } else { 0.0 };
        let rates = [rate(k[0], k[1]), rate(k[0], k[1]), rate(k[2], k[3]), rate(k[4], k[5])];
        let kind = |i: usize| format!("{:.1} parts {:.2} MB ~{:.2} ms", p[i * 2], mb(p[i * 2 + 1]), ms(p[i * 2 + 1] * rates[i]));
        tracing::info!(
            "pages a refresh holds in part, the part asked for as a refresh had taken it (nothing written in it since), per frame \
             (VICTORY_PART_TAKEN={}: {}): copies whose memory the card owns in part {} (and their guards opened and set again, \
             not counted here), other copies in the card's memory {}, title buffers in the PC's memory {}, windows outside \
             buffers {}",
            u8::from(part_taken_on()),
            if part_taken_on() { "left as they are" } else { "taken again all the same, as before" },
            kind(0),
            kind(1),
            kind(2),
            kind(3),
        );
    }
    census_line(frames);
    cuts_line(frames);
    let [hits, misses] = [0, 1].map(|i| TAKEN_VIEW_ASKS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if hits + misses > 0.0 {
        tracing::info!(
            "ranges taken whole remembered a copy (VICTORY_TAKEN_VIEWS={}): asks per frame that found one holding the range {:.0}, \
             that found none {:.0} ({:.1} % found)",
            taken_views(),
            hits,
            misses,
            100.0 * hits / (hits + misses)
        );
    }
}

/// Round 20's cuts, per frame (threads' sum), when one is on:
/// `VICTORY_SOFT_WALK` (`crate::watch::soft_walk`) and
/// `VICTORY_TABLE_COMPARE` ([`table_compare`]).
fn cuts_line(frames: f64) {
    let w: Vec<f64> = SOFT_WALK.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let t: Vec<f64> = TABLE_COMPARED.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let mb = |v: f64| v / (1 << 20) as f64;
    let walk = crate::watch::soft_walk();
    if walk != 0 {
        tracing::info!(
            "table ranges walked page by page per frame (VICTORY_SOFT_WALK={}): {:.0} walked in {:.2} ms, {:.0} said to have \
             nothing new ({:.2} MB){}",
            if walk == 1 { "verify" } else { "1" },
            w[0],
            w[1] / 1e6,
            w[2],
            mb(w[3]),
            if walk == 1 {
                format!(
                    "; refreshed all the same (verify): {:.0} refreshes {:.2} ms, of them {:.0} took something ({:.3} MB: a write \
                     the walk would have missed, or one made between the walk and the refresh)",
                    w[4],
                    w[7] / 1e6,
                    w[5],
                    mb(w[6])
                )
            } else {
                String::new()
            },
        );
    }
    if table_compare() {
        tracing::info!(
            "windows' takes of the runtime's table's pages compared before written per frame (VICTORY_TABLE_COMPARE=1): {:.0} takes, \
             {:.2} MB read and compared, {:.2} MB of parts that differed written, {:.2} MB left as they were, {:.2} ms",
            t[0],
            mb(t[1]),
            mb(t[2]),
            mb(t[1] - t[2]),
            t[3] / 1e6,
        );
    }
}

/// The [`census`]'s line, per frame: by kind of copy, the refreshes and
/// their time, the asking's apart; the bytes taken by why; of the bytes
/// compared, those that were as the copy held them; the landed pages
/// compared; the lane's copies by where (`crate::host::lane_text`).
fn census_line(frames: f64) {
    let c: Vec<f64> = CENSUS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let t: Vec<f64> = CENSUS_TIME.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let e: Vec<f64> = CENSUS_ECHO.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let lane = crate::host::lane_text(frames);
    if census() == 0 {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    let names = ["in the card's memory", "title buffers in the PC's memory", "windows outside buffers"];
    let kinds: Vec<String> = (0..3)
        .map(|k| {
            let (t, c) = (&t[k * CT..(k + 1) * CT], &c[k * CENSUS_REASONS * 3..(k + 1) * CENSUS_REASONS * 3]);
            let ms = |slot: usize| t[slot] / 1e6;
            let r = |reason: usize, j: usize| c[reason * 3 + j];
            let compared: f64 = (0..CENSUS_REASONS).map(|i| r(i, 1)).sum();
            let same: f64 = (0..CENSUS_REASONS).map(|i| r(i, 2)).sum();
            let pct = |i: usize| if r(i, 1) > 0.0 { format!("{:.0} %", 100.0 * r(i, 2) / r(i, 1)) } else { "-".into() };
            format!(
                "{}: {:.0} refreshes {:.2} ms ({:.0} took nothing, {:.2} ms), asking {:.2} ms, taking {:.2} ms; taken: first {:.2} MB, \
                 again by the kernel's parts {:.2} MB, the runtime's table's pages {:.2} MB, view blocks guarded again {:.2} MB, view \
                 blocks left open {:.2} MB, not watched {:.2} MB; compared {:.2} MB, as they were {:.2} MB (first {}, parts {}, table {}, \
                 guarded again {}, left open {}, not watched {}); of the taking: the census' own compares {:.2} ms, other spreads' \
                 jobs run while waiting {:.2} ms, waiting for the kept threads {:.2} ms, the parts' own work {:.2} ms (any thread); \
                 protections changed {:.0} ({:.2} ms); askings the runtime's table answered alone {:.0} ({:.2} ms)",
                names[k],
                t[T_REFRESHES],
                ms(T_ALL),
                t[T_NOTHING],
                ms(T_NOTHING_NS),
                ms(T_ASKING),
                ms(T_TAKING),
                mb(r(C_FIRST, 0)),
                mb(r(C_PARTS, 0)),
                mb(r(C_SOFT, 0)),
                mb(r(C_VIEW_GUARDED, 0)),
                mb(r(C_VIEW_OPEN, 0)),
                mb(r(C_WHOLE, 0)),
                mb(compared),
                mb(same),
                pct(C_FIRST),
                pct(C_PARTS),
                pct(C_SOFT),
                pct(C_VIEW_GUARDED),
                pct(C_VIEW_OPEN),
                pct(C_WHOLE),
                ms(T_CENSUS),
                ms(T_FOREIGN),
                ms(T_WAITED),
                ms(T_OWN),
                t[T_PROTECTS],
                ms(T_PROTECT_NS),
                t[T_TABLE_ASKS],
                ms(T_TABLE_ASK_NS),
            )
        })
        .collect();
    tracing::info!(
        "copy census per frame (VICTORY_COPY_CENSUS={}: counters only, one refresh in {} of each thread compared before it takes; \
         threads' sum): {}; landed pages compared {:.2} MB {:.2} ms; {}",
        census(),
        census(),
        kinds.join("; "),
        mb(e[0]),
        e[1] / 1e6,
        lane,
    );
}

/// For the frame-rate line: where the CPU's search for shader writes goes
/// (per frame). A copy of a title buffer can go to the card's memory,
/// where the card does the search (`VICTORY_CARD_BUFFERS_MIN_MB`); a
/// window outside buffers cannot as the code stands.
pub(crate) fn back_line(frames: f64) {
    let c: Vec<f64> = BACK_CLASS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if c.iter().all(|&v| v == 0.0) {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "shader writes looked for on the CPU per frame: {:.1} MB compared in {:.0} ranges of windows outside buffers ({:.1} MB \
         snapshotted), {:.1} MB in {:.0} ranges of title buffers' copies ({:.1} MB snapshotted), of them {:.1} MB in copies \
         of 1 MiB or more (VICTORY_CARD_BUFFERS_MIN_MB=1 would have the card look there)",
        mb(c[2]),
        c[5],
        mb(c[0]),
        mb(c[3]),
        c[6],
        mb(c[1]),
        mb(c[4]),
    );
}

/// Whether the first copy of a new window outside buffers is handed to a
/// kept thread when [`loose`] makes the window (`VICTORY_WINDOW_COPY_AHEAD=1`;
/// off by default: `0`, the copy is left to the refresh at preparing, as
/// before). Read once, said once.
///
/// What it is for (brief-long-frames.md, 2.2): a window is made on a
/// translating thread and copies nothing; its first copy, up to 4 MiB, is
/// taken by the submission that first refreshes it, at preparing, which waits
/// for it before the submission goes. When the world streams in, 30-45
/// windows a second are made, and their first copies are most of the "title
/// memory copies" of the long frames (16-31 ms, ~120 MB). With the switch the
/// copy of the range that made the window is taken on a kept thread right
/// away, while the lists that use it are still being recorded; the refresh at
/// preparing then finds those pages taken and copies only what the title
/// wrote since, as for any window taken before.
///
/// How it stays right: see [`Shadow::hand_ahead`].
pub(crate) fn copy_ahead() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_WINDOW_COPY_AHEAD").is_some_and(|v| v == "1");
        tracing::info!(
            "first copies of new windows outside buffers (VICTORY_WINDOW_COPY_AHEAD={}): {}",
            u8::from(on),
            if on {
                "handed to the kept threads at the window's making; the refresh at preparing copies what was written since"
            } else {
                "left to the refresh at preparing, as before"
            }
        );
        on
    })
}

/// [`Shadow::ahead`]: no first copy ahead, or done with: nothing to wait for.
const AHEAD_IDLE: u8 = 0;
/// Handed to a kept thread, not begun: a refresh may still take it back.
const AHEAD_QUEUED: u8 = 1;
/// A kept thread is copying it: a refresh waits.
const AHEAD_RUNNING: u8 = 2;
/// Copied, and no refresh has looked at the copy since.
const AHEAD_DONE: u8 = 3;

/// Told when a first copy ahead ends ([`Shadow::ahead_end`]), to the
/// refreshes that wait for one ([`Shadow::ahead_settle`]).
static AHEAD_WAIT: (Mutex<()>, std::sync::Condvar) = (Mutex::new(()), std::sync::Condvar::new());

/// Since the last line ([`ahead_line`]), the first copies of new windows
/// handed to the kept threads ([`copy_ahead`]): the places below.
static AHEAD: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// Windows handed to the kept threads.
const A_HANDED: usize = 0;
/// Windows copied ahead, their bytes, and the kept threads' microseconds.
const A_COPIED: usize = 1;
const A_BYTES: usize = 2;
const A_US: usize = 3;
/// Refreshes at preparing that found a window copied ahead (done, or waited
/// for), and the bytes that copy had taken: not taken by the refresh.
const A_FOUND: usize = 4;
const A_SAVED: usize = 5;
/// Waits of a refresh for a first copy ahead still running, microseconds.
const A_WAITS: usize = 6;
const A_WAIT_US: usize = 7;
/// Not handed over: the kept threads had [`later_most`] waiting already.
const A_BUSY: usize = 8;
/// Copied ahead, then let go before any refresh looked at it; bytes.
const A_WASTED: usize = 9;
const A_WASTED_BYTES: usize = 10;
/// Handed over, and a refresh came before a kept thread began it: the
/// refresh took it back and copied it itself.
const A_LATE: usize = 11;

/// Since the start, for the long-frame line (`crate::host`): windows made;
/// bytes refreshes took of pages never taken, of pages taken before; bytes
/// first copies ahead took.
static WINDOWS_MADE: AtomicU64 = AtomicU64::new(0);
static TAKEN_ALL: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static AHEAD_ALL: AtomicU64 = AtomicU64::new(0);

/// [`WINDOWS_MADE`], [`TAKEN_ALL`] and [`AHEAD_ALL`] as they stand (never
/// taken back: the caller keeps the last values).
pub(crate) fn frame_counts() -> [u64; 4] {
    [
        WINDOWS_MADE.load(Ordering::Relaxed),
        TAKEN_ALL[0].load(Ordering::Relaxed),
        TAKEN_ALL[1].load(Ordering::Relaxed),
        AHEAD_ALL.load(Ordering::Relaxed),
    ]
}

thread_local! {
    /// Whether this thread is taking a first copy ahead
    /// ([`Shadow::run_ahead`]): not counted with the refreshes', and not
    /// spread over the kept threads.
    static AHEAD_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Tests: run by [`Shadow::copy_stale`] on this thread once the pages are
    /// stamped and before their bytes are taken.
    static STAMPED_IN_TEST: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
    /// Tests: run by [`Shadow::run_ahead`] on this thread once it has begun
    /// (the copy marked running) and before it asks or copies anything.
    static AHEAD_BEGUN_IN_TEST: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

impl Shadow {
    /// [`loose`] made this window and put it in the table: the first copy of
    /// `[from, to)` (the range the ask that made it names; for an ask without
    /// a length, from the ask to the window's end, as the refresh of a root
    /// view takes it) goes to a kept thread now ([`copy_ahead`]). The window
    /// was marked [`AHEAD_QUEUED`] before it went into the table
    /// ([`Shadow::mark_ahead`]).
    ///
    /// Why it is right. The copy ahead is [`Shadow::update`]'s own work
    /// (`update_in`: the write watch asked, the stale pages stamped under
    /// `copied`'s lock, then their bytes taken), done by another thread at
    /// another time. What could go wrong, and why it does not:
    ///
    /// 1. Two takes of one page at once. `copied`'s lock is held while pages
    ///    are stamped, not while their bytes go in: two refreshes of one copy
    ///    at once could stamp a page with a newer asking and leave the older
    ///    bytes of the other in it. So the copy ahead and every refresh of the
    ///    window never overlap: `ahead` is set to queued before the window
    ///    can be found by any other thread (before the table's insert), and
    ///    everything that reads the stamps or writes the copy for a
    ///    submission ([`Shadow::update`], [`Shadow::nothing_new`],
    ///    [`Shadow::writing`], [`Shadow::placed_copy`],
    ///    [`Shadow::forward_into`]) first settles it
    ///    ([`Shadow::ahead_settle`]): one not begun is taken back (the kept
    ///    thread, finding it so, does nothing), one running is waited for,
    ///    one done is seen as done. Taking back and beginning are one
    ///    compare-exchange each on `ahead`: only one of the two wins. After
    ///    the settle nothing of the copy ahead runs again, ever: it is handed
    ///    out once, at the making.
    /// 2. A submission sent while the copy ahead still writes. Every
    ///    submission that uses the window refreshes it (a step of each list
    ///    that asked for it) or declares a write to it, so it settles the copy
    ///    ahead before its refreshes are done and before it goes: a running
    ///    copy is waited for, and the end of the copy (a release store of
    ///    `ahead`, read with acquire by the settle) puts its bytes and stamps
    ///    before the refresh's look. For a window with a card side the copy
    ///    ahead notes what it took as to go up (`card_changed`) after the
    ///    bytes are in, as a refresh does; the submission takes those notes
    ///    after its refreshes (`Host::card_before`), so they go with it, or
    ///    went with an earlier submission (which ran first on the queue). No
    ///    submission in the air reads the window while the copy ahead runs:
    ///    one that did would have settled it first. (A view in a heap the
    ///    card reads without a refresh step would see the copy half done
    ///    where before it saw zeros: neither is what the title wrote, and
    ///    such views keep what their first refresh copied in any case.)
    /// 3. The window let go, or the copies torn down, meanwhile. The job holds
    ///    the window (an `Arc`), so its buffer and mapping stay while it
    ///    runs; a window held by more than the table is not idle, so
    ///    [`let_go_idle`] and superseding leave it until the job ends. A
    ///    window let go before any refresh looked at it is counted as copied
    ///    for nothing when it goes (`Drop`).
    /// 4. The write watch. The copy ahead asks [`crate::watch::writes`] for
    ///    its range exactly as the refresh does (a kernel asking that resets
    ///    what it reports, noted in the journal under the range's hold, or
    ///    the journal's answer where a submission's asking stands) and stamps
    ///    the pages with that asking's number before reading them. A title
    ///    write after the asking is either in the bytes read, or noted by a
    ///    later asking with a higher number, which makes the refresh take the
    ///    page again: nothing between "asked" and "copied" is lost, as for any
    ///    refresh.
    /// 5. The counts. The copy ahead is not counted with the refreshes'
    ///    copies ("copies by kind", the frame line's "title memory copies",
    ///    the long-frame line's pages taken), but in its own ([`ahead_line`]);
    ///    a refresh that waits for it counts the wait, which is the
    ///    submitting thread's time.
    ///
    /// Bounded: at most [`later_most`] wait and [`later_at_once`] run, on the
    /// kept threads only when nothing of a waiting thread's is queued, and
    /// never on a thread that waits for its own jobs. Past that, the copy
    /// is left to the refresh at preparing, as without the switch (counted).
    fn hand_ahead(self: &Arc<Self>, from: usize, to: usize) {
        if from >= to {
            // (Nothing to copy: as if never handed out.)
            let _ = self.ahead.compare_exchange(AHEAD_QUEUED, AHEAD_IDLE, Ordering::AcqRel, Ordering::Acquire);
            return;
        }
        let shadow = self.clone();
        if wide_later(Box::new(move || {
            shadow.run_ahead(from, to);
        })) {
            AHEAD[A_HANDED].fetch_add(1, Ordering::Relaxed);
            return;
        }
        // The kept threads have enough waiting: left to the refresh at
        // preparing (unless one took it back already).
        if self.ahead.compare_exchange(AHEAD_QUEUED, AHEAD_IDLE, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            AHEAD[A_BUSY].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A window just made, not yet in the table: its first copy is to go
    /// ahead ([`Shadow::hand_ahead`]). Whether it may: a copy of title
    /// memory, of memory the title writes, and not an arena.
    fn mark_ahead(&self) -> bool {
        if self.place.is_some() || self.gpu_only || self.own_sided() || self.data.is_null() {
            return false;
        }
        self.ahead.store(AHEAD_QUEUED, Ordering::Release);
        true
    }

    /// On a kept thread: the first copy of `[from, to)` (title addresses,
    /// inside the window), unless a refresh took it back. Whether it copied.
    fn run_ahead(&self, from: usize, to: usize) -> bool {
        if self.ahead.compare_exchange(AHEAD_QUEUED, AHEAD_RUNNING, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return false;
        }
        #[cfg(test)]
        if let Some(mut hook) = AHEAD_BEGUN_IN_TEST.take() {
            hook();
            AHEAD_BEGUN_IN_TEST.set(Some(hook));
        }
        let _ahead = crate::timeline::span("a window's first copy, ahead");
        let began = std::time::Instant::now();
        // As `Shadow::update` takes it (it would settle this very copy).
        AHEAD_HERE.set(true);
        let bytes = self.update_in(from, to);
        AHEAD_HERE.set(false);
        let us = began.elapsed().as_micros() as u64;
        AHEAD[A_COPIED].fetch_add(1, Ordering::Relaxed);
        AHEAD[A_BYTES].fetch_add(bytes as u64, Ordering::Relaxed);
        AHEAD[A_US].fetch_add(us, Ordering::Relaxed);
        AHEAD_ALL.fetch_add(bytes as u64, Ordering::Relaxed);
        self.ahead_bytes.store(bytes as u64, Ordering::Relaxed);
        self.ahead_end(AHEAD_DONE);
        true
    }

    /// The first copy ahead is `state` now; refreshes waiting for it are
    /// told.
    fn ahead_end(&self, state: u8) {
        // (Release: the bytes, the stamps and `ahead_bytes` before it.)
        self.ahead.store(state, Ordering::Release);
        // (Under the lock: a waiter that saw it running is waiting by now.)
        let _told = AHEAD_WAIT.0.lock().unwrap_or_else(|e| e.into_inner());
        AHEAD_WAIT.1.notify_all();
    }

    /// Before a refresh or anything of a submission's looks at the copy's
    /// stamps or writes the copy: a first copy ahead not begun is taken
    /// back (the caller copies it as without the switch), one running is
    /// waited for, one done is noted as seen. Nothing to do (one load)
    /// unless a copy ahead was handed out and not yet seen.
    fn ahead_settle(&self) {
        if self.ahead.load(Ordering::Acquire) == AHEAD_IDLE {
            return;
        }
        self.ahead_settle_slow();
    }

    #[cold]
    fn ahead_settle_slow(&self) {
        let mut waited: Option<std::time::Instant> = None;
        loop {
            match self.ahead.load(Ordering::Acquire) {
                AHEAD_QUEUED => {
                    if self.ahead.compare_exchange(AHEAD_QUEUED, AHEAD_IDLE, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                        if self.ahead_streamed.swap(false, Ordering::Relaxed) {
                            STREAMED[S_LATE].fetch_add(1, Ordering::Relaxed);
                        } else {
                            AHEAD[A_LATE].fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                }
                AHEAD_RUNNING => {
                    waited.get_or_insert_with(std::time::Instant::now);
                    let mut held = AHEAD_WAIT.0.lock().unwrap_or_else(|e| e.into_inner());
                    while self.ahead.load(Ordering::Acquire) == AHEAD_RUNNING {
                        held = AHEAD_WAIT.1.wait(held).unwrap_or_else(|e| e.into_inner());
                    }
                }
                AHEAD_DONE => {
                    if self.ahead.compare_exchange(AHEAD_DONE, AHEAD_IDLE, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                        if !self.ahead_streamed.swap(false, Ordering::Relaxed) {
                            AHEAD[A_FOUND].fetch_add(1, Ordering::Relaxed);
                            AHEAD[A_SAVED].fetch_add(self.ahead_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
                        }
                        break;
                    }
                }
                _ => break,
            }
        }
        if let Some(began) = waited {
            AHEAD[A_WAITS].fetch_add(1, Ordering::Relaxed);
            AHEAD[A_WAIT_US].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
}

/// Whether the bytes of a DirectStorage read are copied into the windows over
/// them on a kept thread as the read completes, instead of by the next
/// refresh on the submitting thread (`VICTORY_COPY_AHEAD=1`; off by
/// default; with `VICTORY_AB` naming it, on and off while the title runs).
///
/// Why (`scene-load-r15.md`, 3 A): at the quick cuts the lane copies 20.7 ms
/// of title memory a long frame, 75 MB, most of it pages taken again in
/// copies of 64 KiB and more, streaming-sized; the counter "taken again ...
/// in pages a DirectStorage read put bytes into after their last take more
/// than 5 ms before" (`crate::host::made`) says how much of it a copy at the
/// read's completion could take off the lane.
///
/// What it does: for each window over the read ([`LOOSE`], own keys) that is
/// a plain window ([`Shadow::plain_window`]: no card side, not in place, not
/// only the card's, nothing of the card's, no shaders' writes pending), the
/// window's part of the read goes to a kept thread ([`wide_later`]) as a
/// copy ahead: [`Shadow::update`]'s own work (the write watch asked for the
/// range, the stale pages stamped, their bytes taken, the parts and guards as
/// a refresh notes them), on the kept thread, marked as the first copies of
/// new windows are ([`Shadow::hand_ahead`]).
///
/// Why it is right, after [`Shadow::hand_ahead`]'s points, of which 1 and 2
/// need more for a window that is in the table already:
///
/// 1. Two takes of one page at once. A new window's first copy can overlap
///    no refresh, as nothing finds the window before it is marked. One in the
///    table can be in a refresh now. So everything that reads its stamps or
///    writes it for a submission counts itself in while it runs
///    ([`Shadow::enter`]: [`Shadow::update`], [`Shadow::writing`],
///    [`Shadow::placed_copy`], [`Shadow::forward_into`]; and
///    [`Shadow::nothing_new`], which only reads the stamps), and the copy
///    ahead, once marked running, begins only if none is in
///    ([`Shadow::run_streamed`]; else it gives the window back, left to the
///    refresh). The count and the mark are each written and then the other
///    read, each side behind a sequentially consistent fence: either the copy
///    sees the one counted in and gives up, or the one counted in sees the
///    mark and settles it (waits for it, or takes it back), as for a first
///    copy.
/// 2. Submissions in the air. A plain window is read by flights where the
///    CPU writes it, and the lane refreshes such windows today with flights
///    reading them (`crate::host`'s `lane_only` says why that is right:
///    the title does not write what they read). Shaders that write the window
///    make it no plain window first: a submission that declares a write takes
///    a snapshot ([`Shadow::writing`], counted in: it waits for the copy),
///    and one in the air with writes pending makes the copy ahead not be
///    handed out, or given back at its start.
/// 3. `nothing_new`. A window marked for a copy ahead (queued, running or
///    done and not yet seen) is never said to have nothing new: the
///    submission's refresh looks, and settles it first.
///
/// What it costs off: one load of a switch per read; and in the five calls
/// above nothing (counted in only with the switch on or named in
/// `VICTORY_AB`, read once).
fn copy_streamed_wanted() -> bool {
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| {
        #[cfg(feature = "diagnostics")]
        let named = crate::ab::bit("VICTORY_COPY_AHEAD").is_some();
        #[cfg(not(feature = "diagnostics"))]
        let named = false;
        let wanted = named || crate::switch::on("VICTORY_COPY_AHEAD");
        tracing::info!(
            "streamed bytes into windows (VICTORY_COPY_AHEAD={}): {}",
            u8::from(wanted),
            if named {
                "copied ahead on the kept threads as the reads complete while VICTORY_AB has it on"
            } else if wanted {
                "copied ahead on the kept threads as the reads complete; the refresh copies what was written since"
            } else {
                "left to the refresh at preparing, as before"
            }
        );
        wanted
    })
}

/// [`copy_streamed_wanted`], and on now.
pub(crate) fn copy_streamed_on() -> bool {
    if !copy_streamed_wanted() {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_COPY_AHEAD") {
        return on;
    }
    true
}

/// Since the start ([`copy_streamed`]): windows' parts handed to the kept
/// threads, copied, their bytes, the kept threads' microseconds; given back
/// at the start as something was in the window or it was no plain window any
/// more; not handed over (no plain window, a copy ahead of it pending, or the
/// kept threads had enough waiting); taken back by a refresh before begun.
static STREAMED: [AtomicU64; crate::host::made::STREAMED] = [const { AtomicU64::new(0) }; crate::host::made::STREAMED];
const S_HANDED: usize = 0;
const S_COPIED: usize = 1;
const S_BYTES: usize = 2;
const S_US: usize = 3;
const S_BUSY: usize = 4;
const S_SKIPPED: usize = 5;
const S_LATE: usize = 6;

/// [`STREAMED`] as they stand (`crate::host::made`).
pub(crate) fn streamed_counts() -> [u64; crate::host::made::STREAMED] {
    std::array::from_fn(|i| STREAMED[i].load(Ordering::Relaxed))
}

/// A DirectStorage read put its bytes at `[at, at + len)` and the GPU side
/// has been told ([`crate::synctell::Telling`]'s drop): with
/// [`copy_streamed_on`], the windows over them copy them ahead.
pub(crate) fn copy_streamed(at: usize, len: usize) {
    if len == 0 || !copy_streamed_on() {
        return;
    }
    let (from, to) = (at as u64, (at + len) as u64);
    // The windows over the read, by their own keys (a window begins at most
    // the longest window's length before the read).
    let found: Vec<Arc<Shadow>> = {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        let back = from.saturating_sub(LONGEST_WINDOW.load(Ordering::Relaxed));
        map.range((back, 0)..(to, 0))
            .filter(|(key, s)| own_key(key, s) && s.start < to && s.start + s.len > from)
            .map(|(_, s)| s.clone())
            .collect()
    };
    for shadow in found {
        let (a, b) = (from.max(shadow.start) as usize, to.min(shadow.start + shadow.len) as usize);
        if a >= b || !shadow.plain_window() || shadow.data.is_null() || shadow.own_sided() || crate::watch::gpu_only(a, b) {
            STREAMED[S_SKIPPED].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if shadow.ahead.compare_exchange(AHEAD_IDLE, AHEAD_QUEUED, Ordering::AcqRel, Ordering::Acquire).is_err() {
            STREAMED[S_SKIPPED].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        shadow.ahead_streamed.store(true, Ordering::Relaxed);
        let job = shadow.clone();
        if wide_later(Box::new(move || job.run_streamed(a, b))) {
            STREAMED[S_HANDED].fetch_add(1, Ordering::Relaxed);
        } else if shadow.ahead.compare_exchange(AHEAD_QUEUED, AHEAD_IDLE, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            // The kept threads have enough waiting: left to the refresh.
            shadow.ahead_streamed.store(false, Ordering::Relaxed);
            STREAMED[S_SKIPPED].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What [`Shadow::enter`] and [`Shadow::users_in`] return: counted out of
/// [`Shadow::users`] when dropped.
pub(crate) struct Users<'a>(&'a Shadow, bool);

impl Drop for Users<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.users.fetch_sub(1, Ordering::Release);
        }
    }
}

impl Shadow {
    /// Before a refresh or anything of a submission's reads the stamps or
    /// writes the copy: counted in while what this returns lives (with
    /// [`copy_streamed_wanted`]), then [`Shadow::ahead_settle`].
    fn enter(&self) -> Users<'_> {
        let users = self.users_in();
        self.ahead_settle();
        users
    }

    /// Counted in ([`Shadow::enter`] without the settle), for a look at the
    /// stamps only ([`Shadow::nothing_new`]).
    fn users_in(&self) -> Users<'_> {
        let counted = copy_streamed_wanted();
        if counted {
            self.users.fetch_add(1, Ordering::SeqCst);
            // (Then the mark is read: see `copy_streamed`, 1.)
            std::sync::atomic::fence(Ordering::SeqCst);
        }
        Users(self, counted)
    }

    /// On a kept thread: the copy ahead of `[from, to)` (title addresses,
    /// inside the window) of a read's bytes ([`copy_streamed`]), unless a
    /// refresh took it back, or one is in the window now, or it is no plain
    /// window any more.
    fn run_streamed(&self, from: usize, to: usize) {
        if self.ahead.compare_exchange(AHEAD_QUEUED, AHEAD_RUNNING, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        // (The mark written, then the count read: see `copy_streamed`, 1.)
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.users.load(Ordering::SeqCst) != 0 || !self.plain_window() {
            STREAMED[S_BUSY].fetch_add(1, Ordering::Relaxed);
            self.ahead_streamed.store(false, Ordering::Relaxed);
            self.ahead_end(AHEAD_IDLE);
            return;
        }
        let _ahead = crate::timeline::span("streamed bytes copied ahead");
        let began = std::time::Instant::now();
        // As `Shadow::update` takes it (it would settle this very copy), not
        // counted with the refreshes' copies.
        AHEAD_HERE.set(true);
        let bytes = self.update_in(from, to);
        AHEAD_HERE.set(false);
        STREAMED[S_COPIED].fetch_add(1, Ordering::Relaxed);
        STREAMED[S_BYTES].fetch_add(bytes as u64, Ordering::Relaxed);
        STREAMED[S_US].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.ahead_bytes.store(bytes as u64, Ordering::Relaxed);
        self.ahead_end(AHEAD_DONE);
    }
}

/// For the frame-rate line (every second, beside "copies by kind"): the first
/// copies of new windows handed to the kept threads ([`copy_ahead`]), per
/// frame. Said with the switch off too (all 0).
pub(crate) fn ahead_line(frames: f64) {
    let on = copy_ahead();
    let a: Vec<f64> = AHEAD.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let mb = |v: f64| v / (1 << 20) as f64;
    let ms = |v: f64| v / 1000.0;
    tracing::info!(
        "first copies of new windows ahead per frame: {:.2} windows copied ahead on the kept threads ({:.2} handed over), {:.2} MB, \
         {:.2} ms of their time; {:.2} refreshes at preparing found the pages taken ahead ({:.2} MB not copied there); preparing \
         waited for an ahead copy still running {:.2} times, {:.2} ms; {:.2} taken back by preparing before a kept thread began \
         them; {:.2} left to preparing, the kept threads busy ({} waiting at most, {} at once); {:.2} copied ahead and let go \
         before any refresh used them ({:.2} MB) (VICTORY_WINDOW_COPY_AHEAD={})",
        a[A_COPIED],
        a[A_HANDED],
        mb(a[A_BYTES]),
        ms(a[A_US]),
        a[A_FOUND],
        mb(a[A_SAVED]),
        a[A_WAITS],
        ms(a[A_WAIT_US]),
        a[A_LATE],
        a[A_BUSY],
        later_most(),
        later_at_once(),
        a[A_WASTED],
        mb(a[A_WASTED_BYTES]),
        u8::from(on),
    );
}

#[cfg(test)]
mod wide_tests {
    use super::{Job, PIECE, WIDE_JOB, copy_jobs, copy_jobs_of, find_pieces, wide, wide_threads_for};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A quarter of the processors, 2 to 6, unless `VICTORY_WIDE_THREADS`
    /// gives a number (at most 31; 0 and words are ignored).
    #[test]
    fn helpers_are_a_quarter_of_the_processors_or_as_asked() {
        assert_eq!(wide_threads_for(None, Some(32)), 6);
        assert_eq!(wide_threads_for(None, Some(16)), 4);
        assert_eq!(wide_threads_for(None, Some(4)), 2);
        assert_eq!(wide_threads_for(None, None), 4);
        assert_eq!(wide_threads_for(Some("12"), Some(32)), 12);
        assert_eq!(wide_threads_for(Some(" 10 "), Some(32)), 10);
        assert_eq!(wide_threads_for(Some("64"), Some(32)), 31);
        assert_eq!(wide_threads_for(Some("0"), Some(32)), 6);
        assert_eq!(wide_threads_for(Some("many"), Some(32)), 6);
    }

    /// Every job runs once, however many there are, and `wide` returns
    /// only when all have.
    #[test]
    fn all_jobs_run_before_wide_returns() {
        for n in [0usize, 1, 2, 7, 300] {
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs: Vec<Job> = (0..n)
                .map(|i| {
                    let ran = ran.clone();
                    Box::new(move || {
                        ran.fetch_add(i + 1, Ordering::Relaxed);
                    }) as Job
                })
                .collect();
            wide(jobs);
            assert_eq!(ran.load(Ordering::Relaxed), n * (n + 1) / 2, "{n} jobs");
        }
    }

    /// Copies cut into jobs copy every byte once: long ones, short ones
    /// and empty ones.
    #[test]
    fn copies_cut_into_jobs_copy_the_same_bytes() {
        let len = 3 * WIDE_JOB + 12345;
        let src: Vec<u8> = (0..len).map(|i| (i * 31 + i / 977) as u8).collect();
        let mut dst = vec![0u8; len];
        let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
        // Ranges of the buffer, each to the same offsets of the other.
        let cuts = [0, 1, 1, 4096, 70_000, WIDE_JOB + 3, 2 * WIDE_JOB + 3, 2 * WIDE_JOB + 9, len];
        let copies: Vec<(usize, usize, usize)> = cuts.windows(2).map(|w| (s + w[0], d + w[0], w[1] - w[0])).collect();
        let jobs = copy_jobs(copies.clone());
        assert!(jobs.len() >= 3);
        wide(jobs);
        assert!(src == dst);
        // In small pieces too, handed off and waited for later.
        dst.iter_mut().for_each(|b| *b = 0);
        let jobs = copy_jobs_of(copies, PIECE);
        assert!(jobs.len() >= len / PIECE);
        super::wide_spawn(jobs).wait();
        assert!(src == dst);
    }

    /// Jobs handed off run once each, and their drop waits for them.
    #[test]
    fn spawned_jobs_are_waited_for_when_dropped() {
        let ran = Arc::new(AtomicUsize::new(0));
        let jobs: Vec<Job> = (0..50)
            .map(|_| {
                let ran = ran.clone();
                Box::new(move || {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                    ran.fetch_add(1, Ordering::Relaxed);
                }) as Job
            })
            .collect();
        drop(super::wide_spawn(jobs));
        assert_eq!(ran.load(Ordering::Relaxed), 50);
    }

    /// The pieces found on several threads are the ones a walk piece by
    /// piece finds, for copies that start anywhere in a 64 KiB piece of
    /// title memory and ranges that start and end anywhere.
    #[test]
    fn pieces_found_wide_are_those_found_one_by_one() {
        let len = 5 * WIDE_JOB / 2 + 777;
        let old: Vec<u8> = (0..len).map(|i| (i * 7 + i / 513) as u8).collect();
        let mut now = old.clone();
        // Changes: single bytes at piece edges, a run across two pieces,
        // the last byte, and nothing in between.
        for at in [0usize, 1, PIECE - 1, PIECE, 3 * PIECE + 5, WIDE_JOB - 1, WIDE_JOB, WIDE_JOB + PIECE / 2, 2 * WIDE_JOB + 9, len - 1] {
            now[at] ^= 0x5a;
        }
        for byte in &mut now[9 * PIECE - 40..9 * PIECE + 40] {
            *byte ^= 0x01;
        }
        let (data, before) = (now.as_ptr() as usize, old.as_ptr() as usize);
        let mut scans = Vec::new();
        let mut wanted = Vec::new();
        for start in [0usize, 4096, PIECE - 16, 0xd_b790_df00] {
            for (from, to) in [(0, len), (0, 1), (1, 2), (PIECE - 1, PIECE + 1), (3 * PIECE, 3 * PIECE), (12345, len - 1), (WIDE_JOB - 3, 2 * WIDE_JOB + 10)] {
                scans.push((data, before, start, from, to));
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    if now[at..at + n] != old[at..at + n] {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                wanted.push(pieces);
            }
        }
        // A scan of nothing (a range whose snapshot is gone).
        scans.push((0, 0, 0, 0, 0));
        wanted.push(Vec::new());
        assert_eq!(find_pieces(scans), wanted);
    }
}

/// What [`Shadow::copy_back`] does with a piece that differs from the
/// snapshot: `host` is the copy's bytes there, `old` the snapshot's. From
/// the first byte that differs to the last, title memory is read into
/// `title` (scratch, sized to that stretch) by `read` (the stretch's offset
/// in the piece, where to), the GPU's bytes are put in and `host` takes the
/// result. The stretch's offset in the piece and its length if that changed
/// title memory; none if nothing differs or title memory is not there.
/// `runs` takes the runs of the stretch (offsets into `title`, lengths)
/// whose bytes are the GPU's and differ from the title's as read: only
/// those are to be written, so a title write that lands between the read
/// and the write elsewhere in the stretch stays (upstream VIctory #2009).
/// `mask` is scratch.
fn back_piece(
    host: &mut [u8],
    old: &[u8],
    title: &mut Vec<u8>,
    mask: &mut Vec<u8>,
    runs: &mut Vec<(usize, usize)>,
    read: impl FnOnce(usize, &mut [u8]) -> bool,
) -> Option<(usize, usize)> {
    runs.clear();
    // From the first byte that differs to the last: title memory is read
    // and written there only (a shader that sets a few words of a piece
    // cost a read, a walk and a write of all 64 KiB of it).
    let first = first_difference(host, old)?;
    let last = last_difference(host, old).unwrap_or(first);
    let n = last + 1 - first;
    let (host, old) = (&mut host[first..=last], &old[first..=last]);
    title.clear();
    title.resize(n, 0);
    if !read(first, title) {
        return None;
    }
    // Title memory with the GPU's bytes put in; the copy takes the title's
    // bytes in turn.
    // Without a branch, so the loop runs many bytes at a time: the GPU's
    // byte where the copy's byte is not what it was before the submission
    // and the title left its byte as it was, else the title's. (With the
    // two searches above this was 44 ms a frame for 970 pieces.)
    // Where the shader and the title both changed a byte while the GPU ran,
    // the title's stays: the shader computed its byte from the copy's older
    // data (one cleared a bit of a record the title had already replaced,
    // and copying it back broke the title's object: an access violation
    // through 0xffffffff00000000; PalmVIDev e0b70476, VIctory f39c6c2).
    mask.clear();
    mask.resize(n, 0);
    let mut differs = 0u8;
    for (((t, h), o), m) in title.iter_mut().zip(host.iter_mut()).zip(old).zip(mask.iter_mut()) {
        let gpu = if (*h != *o) & (*t == *o) { 0xffu8 } else { 0 };
        let merged = (*t & !gpu) | (*h & gpu);
        *m = merged ^ *t;
        differs |= *m;
        *t = merged;
        *h = merged;
    }
    if differs == 0 {
        return None;
    }
    let mut i = 0;
    while i < n {
        while i < n && mask[i] == 0 {
            i += 1;
        }
        let start = i;
        while i < n && mask[i] != 0 {
            i += 1;
        }
        if i > start {
            runs.push((start, i - start));
        }
    }
    Some((first, n))
}

/// Since the last frame-rate line, of [`Shadow::merge_under_writes`]: pages
/// compared, changed runs put in, and their bytes.
static MERGED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Why [`Shadow::merge_under_writes`] last left the caller to wait.
static STALE_WHY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_stale(why: usize) {
    STALE_WHY.store(why, Ordering::Relaxed);
}

/// [`STALE_WHY`] in words (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn stale_why() -> &'static str {
    const WHY: [&str; 4] = [
        "the memory is not watched",
        "the journal does not say what was written",
        "more changed runs than a submission sends up",
        "no snapshot",
    ];
    WHY[STALE_WHY.load(Ordering::Relaxed).min(3)]
}

/// Since the last frame-rate line, where [`Shadow::merge_under_writes`]'s
/// time went, in ns: 0 asking which pages were written, 1 finding the
/// stale ones, 2 waiting for the locks, 3 the pages compared (the wall
/// time), 4 noting the runs; summed over threads: 5 reading title memory,
/// 6 comparing and putting in. Then 7 (unused), 8 stale pages, 9 calls.
pub(crate) static UNDER_NS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

fn under_ns(i: usize, since: std::time::Instant) -> std::time::Instant {
    let now = std::time::Instant::now();
    UNDER_NS[i].fetch_add((now - since).as_nanos() as u64, Ordering::Relaxed);
    now
}

/// [`UNDER_NS`], taken.
pub(crate) fn under_stats() -> [u64; 10] {
    std::array::from_fn(|i| UNDER_NS[i].swap(0, Ordering::Relaxed))
}

/// [`MERGED`], taken.
pub(crate) fn merged_stats() -> [u64; 3] {
    [0, 1, 2].map(|i| MERGED[i].swap(0, Ordering::Relaxed))
}

/// Adds the time since it was made to [`UNDER_NS`]`[6]` when dropped.
struct Compared(std::time::Instant);

impl Drop for Compared {
    fn drop(&mut self) {
        under_ns(6, self.0);
    }
}

/// [`Shadow::forward_into`]'s bytes: where `bytes` differs from `old` (all
/// three of one length), `here` takes `bytes`; how many it took, and how many
/// it held already.
fn overlay(here: &mut [u8], bytes: &[u8], old: &[u8]) -> (usize, usize) {
    let (mut put, mut same) = (0, 0);
    for ((h, &b), &o) in here.iter_mut().zip(bytes).zip(old) {
        if b == o {
            continue;
        }
        if *h == b {
            same += 1;
        } else {
            *h = b;
            put += 1;
        }
    }
    (put, same)
}

/// The runs of bytes where `now` differs from `was` (of one length), as
/// (offset, bytes) in order: every differing byte is in a run and no equal
/// byte is.
fn changed_runs(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    let n = now.len().min(was.len());
    let mut runs = Vec::new();
    let mut i = 0;
    while i < n {
        // Equal bytes, many at a time while they last (a page looked at
        // under a flight's writes hardly ever differs at all).
        while i + 512 <= n && now[i..i + 512] == was[i..i + 512] {
            i += 512;
        }
        while i + 8 <= n && now[i..i + 8] == was[i..i + 8] {
            i += 8;
        }
        while i < n && now[i] == was[i] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let first = i;
        while i < n && now[i] != was[i] {
            i += 1;
        }
        runs.push((first, i - first));
    }
    runs
}

/// The kernel's page.
const KERNEL_PAGE: usize = 4096;

/// Whether a refresh looks if what counts as written is only what a landing
/// put there, and then sends nothing of it up (`VICTORY_LAND_ECHO=0`: it copies
/// and sends it, as before).
///
/// What shaders wrote comes down, goes into title memory and into the CPU's
/// side of the copy alike. In memory the kernel watches that is a write like
/// any other (it cannot be told as the guards' blocks can, `crate::land`), and
/// the next refresh of it copied the pages and sent them up again: in the dorm
/// 14.4 MB a frame of one copy of 90 MB whose 263 pieces were all fetched and
/// all sent, 28 of 72 MB over the bus in all (run submit-2). Only pages a
/// landing was noted in are compared, 4 KiB at a time: a page that is not the
/// same goes up whole, as before, and so does every other.
fn land_echo() -> bool {
    crate::toggled!("VICTORY_LAND_ECHO")
}

/// Since the last frame-rate line: bytes found to be a landing's alone, and
/// bytes a landing was noted in that were the title's too.
pub(crate) static ECHO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether a refresh compares a page a landing was noted in where it is
/// ([`Shadow::take_landed`]; `VICTORY_LAND_ECHO_INPLACE`, on by default; `0`
/// copies it into a buffer of ours first, and compares that, as before).
///
/// One pass ([`crate::safecopy::changed`]) reads each 32 bytes of title
/// memory once, compares them with the CPU's side and puts them there if
/// they differ. The copy into a buffer was a write of 28.6 MB a frame in
/// town, and a second read of it. What is decided is the same: a page with
/// a new byte goes up whole, as before. A page that is not there is read as
/// before, as zeros.
pub(crate) fn land_echo_in_place() -> bool {
    crate::toggled!("VICTORY_LAND_ECHO_INPLACE") && crate::safecopy::on()
}

/// Since the last landing line: bytes of landed pages compared where they
/// are ([`land_echo_in_place`]).
pub(crate) static ECHO_IN_PLACE: AtomicU64 = AtomicU64::new(0);

/// Round 19, `VICTORY_ECHO_QUIET` (off by default: unset or `0`, the
/// landing's echo is compared at every refresh, as before): a copy in the
/// card's memory the title has not written for [`echo_quiet_frames`] frames
/// is "quiet" (no page of a refresh that no landing was noted in, and no
/// landed page whose compare found a byte of the title's). `count`: compared
/// as before, and counted what a skip would have left and what of it was the
/// title's ([`ECHO_QUIET`]). `1`: a quiet copy's landed pages are not read at
/// its refreshes, but one refresh in [`echo_quiet_check`] compares them and
/// every page left since ("owed"); a byte of the title's found ends the
/// quiet. The risk: a title write to a landed page of a quiet copy reaches
/// the card up to that many refreshes late.
pub(crate) fn echo_quiet() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| echo_quiet_of(std::env::var("VICTORY_ECHO_QUIET").ok().as_deref()) * u8::from(!crate::host::upcheck::on()))
}

/// [`echo_quiet`]'s value: 0 off, [`QUIET_COUNT`], [`QUIET_SKIP`].
fn echo_quiet_of(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("count") => QUIET_COUNT,
        Some("1") | Some("skip") => QUIET_SKIP,
        _ => 0,
    }
}

const QUIET_COUNT: u8 = 1;
const QUIET_SKIP: u8 = 2;

/// `VICTORY_ECHO_QUIET_FRAMES=<n>` (120 by default, at least 1): frames with
/// no write of the title's seen before a copy is quiet ([`echo_quiet`]).
pub(crate) fn echo_quiet_frames() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_ECHO_QUIET_FRAMES").ok().and_then(|v| v.trim().parse().ok()).map_or(120, |n: u64| n.max(1)))
}

/// `VICTORY_ECHO_QUIET_CHECK=<n>` (8 by default, at least 1): with
/// `VICTORY_ECHO_QUIET=1`, one refresh of a quiet copy in `n` compares
/// ([`echo_quiet`]).
pub(crate) fn echo_quiet_check() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_ECHO_QUIET_CHECK").ok().and_then(|v| v.trim().parse().ok()).map_or(8, |n: u32| n.max(1)))
}

/// What a refresh of a copy does with its landed pages ([`echo_choice`]):
/// compares them as before, compares them and counts them as a quiet copy's,
/// compares them and the owed pages (a check), leaves them owed.
const ECHO_COMPARE: u8 = 0;
const ECHO_COUNT: u8 = 1;
const ECHO_CHECK: u8 = 2;
const ECHO_SKIP: u8 = 3;

/// [`echo_quiet`]'s choice for a refresh: `mode`, frames `since` the title's
/// last write seen, `frames` to be quiet, the copy's `n`th quiet refresh
/// (from 0), one in `check` compared.
fn echo_choice(mode: u8, since: u64, frames: u64, n: u32, check: u32) -> u8 {
    if mode == 0 || since < frames {
        return ECHO_COMPARE;
    }
    if mode == QUIET_COUNT {
        return ECHO_COUNT;
    }
    if n.is_multiple_of(check.max(1)) { ECHO_CHECK } else { ECHO_SKIP }
}

/// Since the last landing line ([`echo_quiet`]): bytes of quiet copies'
/// landed pages compared, of them bytes the title had written too (a skip
/// would have missed them), nanoseconds of those compares (threads' sum);
/// bytes left owed (not read); owed bytes compared later, and of them the
/// title's; refreshes of quiet copies.
pub(crate) static ECHO_QUIET: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Round 19, `VICTORY_COPY_CENSUS=<n>` (off by default: unset or `0`;
/// counters only, nothing copied changes): what refreshes take, by kind of
/// copy and by why it is taken ([`census_reason`]), and in one refresh in
/// `n` of each thread the 4 KiB parts of it compared with the copy before it
/// takes them: how much was taken as it was. With it the refreshes are timed
/// (all of them, the asking apart) and the lane's copies split by where they
/// are made (`crate::host` `LANE`). On the copies line ([`kinds_line`]).
pub(crate) fn census() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| census_of(std::env::var("VICTORY_COPY_CENSUS").ok().as_deref()))
}

/// [`census`]'s value.
fn census_of(value: Option<&str>) -> u32 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// Why a refresh takes bytes ([`census_reason`]): never taken; taken again,
/// the kernel's written 4 KiB parts (or a private page written whole); a
/// page the runtime's table stamped since (whole); a block of view memory
/// guarded again after the asking (whole); one left open (resting after a
/// fault, or opened by another hand: whole); memory not watched (all of the
/// range).
const C_FIRST: usize = 0;
const C_PARTS: usize = 1;
const C_SOFT: usize = 2;
const C_VIEW_GUARDED: usize = 3;
const C_VIEW_OPEN: usize = 4;
const C_WHOLE: usize = 5;
const CENSUS_REASONS: usize = 6;

/// Of a page taken again: why ([`C_PARTS`] ...). `parts`: the 4 KiB parts
/// taken; `stamped`: the runtime's table stamped it after the copy took it;
/// `view`: view memory; `guarded`: read-only by our hand now.
fn census_reason(parts: u16, stamped: bool, view: bool, guarded: bool) -> usize {
    if parts != u16::MAX {
        C_PARTS
    } else if stamped {
        C_SOFT
    } else if view && guarded {
        C_VIEW_GUARDED
    } else if view {
        C_VIEW_OPEN
    } else {
        C_PARTS
    }
}

/// Of `title` and `held` (alike in length): the bytes of the parts of
/// `part` bytes that are the same in both.
fn same_parts(title: &[u8], held: &[u8], part: usize) -> usize {
    title.chunks(part).zip(held.chunks(part)).filter(|(t, h)| t == h).map(|(t, _)| t.len()).sum()
}

/// Since the last copies line ([`census`]): by kind of copy (card, PC
/// buffers, windows) and reason, bytes taken, bytes compared, bytes found
/// as they were.
static CENSUS: [AtomicU64; 3 * CENSUS_REASONS * 3] = [const { AtomicU64::new(0) }; 3 * CENSUS_REASONS * 3];

/// Since the last copies line ([`census`]), by kind of copy, [`CT`] each
/// (nanoseconds, threads' sum): refreshes ([`T_REFRESHES`]), their time,
/// asking the watch and the guards, taking, refreshes that took nothing and
/// their time; of the taking: the census' own compares, other threads' jobs
/// run while waiting for the refresh's parts, waiting for the kept threads,
/// the parts' own work on whichever thread; protection changes made by the
/// refresh's thread (time and calls); askings the runtime's table answered
/// alone, and their time.
static CENSUS_TIME: [AtomicU64; 3 * CT] = [const { AtomicU64::new(0) }; 3 * CT];
const CT: usize = 14;
const T_REFRESHES: usize = 0;
const T_ALL: usize = 1;
const T_ASKING: usize = 2;
const T_TAKING: usize = 3;
const T_NOTHING: usize = 4;
const T_NOTHING_NS: usize = 5;
const T_CENSUS: usize = 6;
const T_FOREIGN: usize = 7;
const T_WAITED: usize = 8;
const T_OWN: usize = 9;
const T_PROTECT_NS: usize = 10;
const T_PROTECTS: usize = 11;
const T_TABLE_ASKS: usize = 12;
const T_TABLE_ASK_NS: usize = 13;

/// [`CENSUS_TIME`]: `n` more of `slot` for copies of `kind`.
fn census_time(kind: usize, slot: usize, n: u64) {
    if n != 0 {
        CENSUS_TIME[kind * CT + slot].fetch_add(n, Ordering::Relaxed);
    }
}

thread_local! {
    /// With the [`census`]: nanoseconds this thread spent, since it began,
    /// running jobs of other spreads while it waited for its own
    /// ([`Spawned::finish`]), and waiting for the kept threads.
    static WIDE_SPENT: std::cell::Cell<[u64; 2]> = const { std::cell::Cell::new([0; 2]) };
}

/// [`WIDE_SPENT`] of this thread.
fn wide_spent() -> [u64; 2] {
    WIDE_SPENT.with(std::cell::Cell::get)
}

/// `ns` more of [`WIDE_SPENT`]`[which]`.
fn wide_spend(which: usize, ns: u64) {
    WIDE_SPENT.with(|c| {
        let mut v = c.get();
        v[which] += ns;
        c.set(v);
    });
}

/// Since the last copies line, `VICTORY_SOFT_WALK`
/// (`crate::watch::soft_walk`): ranges of the runtime's table walked page by
/// page and the nanoseconds of it; said to have nothing new, and their
/// bytes; with `verify`, of those refreshed all the same: the refreshes, how
/// many took something ("wrong") and its bytes, and their nanoseconds (what
/// a skip saves).
pub(crate) static SOFT_WALK: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Round 20, `VICTORY_TABLE_COMPARE=1` (off by default): a window's take of
/// memory the runtime's table shows in part reads the title's bytes a 64 KiB
/// page at a time into a buffer of its own, and writes into the copy only the
/// 4 KiB parts that differ ([`Shadow::copy_compared`]). The copy ends as the
/// plain take leaves it, byte for byte: the title's bytes as read, which is
/// all the plain take puts in (what the title writes while either reads is
/// found by the next asking alike). What it saves is the writing of the
/// parts that were as they were; what it costs is reading the copy's.
pub(crate) fn table_compare() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_TABLE_COMPARE");
        if on {
            tracing::info!(
                "windows' takes of the runtime's table's pages compare before they write (VICTORY_TABLE_COMPARE=1): only the \
                 4 KiB parts that differ go into the copy"
            );
        }
        on
    })
}

/// Since the last copies line, [`table_compare`]: takes, bytes read and
/// compared, bytes of the parts that differed (written), nanoseconds
/// (threads' sum).
static TABLE_COMPARED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Of `title` and `held` (alike in length): the runs `(from, to)` of parts of
/// `part` bytes that differ, adjacent ones joined.
fn differing_runs(title: &[u8], held: &[u8], part: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (k, (t, h)) in title.chunks(part).zip(held.chunks(part)).enumerate() {
        if t == h {
            continue;
        }
        let (a, b) = (k * part, k * part + t.len());
        match runs.last_mut() {
            Some(last) if last.1 == a => last.1 = b,
            _ => runs.push((a, b)),
        }
    }
    runs
}

/// Since the last copies line ([`census`]): landed pages compared (the
/// echo), bytes and nanoseconds (threads' sum).
static CENSUS_ECHO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether this refresh is one of the [`census`]'s compared ones (one in
/// `n` on each thread).
fn census_sampled() -> bool {
    thread_local! {
        static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let every = census();
    every != 0
        && N.with(|c| {
            let n = c.get();
            c.set(n.wrapping_add(1));
            n.is_multiple_of(every)
        })
}

/// Whether a refresh of a copy in the card's memory takes, and sends up,
/// the dwords that title memory changed and no others
/// (`VICTORY_SEND_CHANGED=1`; off: the 64 KiB pages written since it last
/// took them, whole). Off since run tile1-0: the room lost its indirect light
/// and geometry exploded; run bis1-0, the same but for this, was right.
///
/// A page that counts as written is mostly not the title's doing, or not all
/// of it: a word the title wrote, and around it what shaders wrote and the
/// title never touched; or only what the relay put into title memory, which
/// the card and the CPU's side hold already ([`Shadow::card_merge_relay`]).
/// Sent up whole, such a page goes over whatever the card holds there that
/// did not come back yet, or never will (a write through a view nobody
/// declared): what stood on the card, newer, was gone.
///
/// What it rests on: the CPU's side is what the card's side was last known
/// to hold, for every range no shader may be writing (no refresh touches
/// the others). So a dword goes up only if title memory holds another value
/// of it than the CPU's side, which then holds it too; title memory is read
/// once, what is compared is what is stored and sent. Dwords, not bytes:
/// no shader writes less, and the title's bytes beside a changed one in its
/// dword are those the CPU's side holds.
///
/// A page never taken goes up whole as long as no shader's write was ever
/// declared for the copy. After that it is compared as any other: the CPU's
/// side and the card's began as zeros, both.
///
/// What it cannot know: that the title wrote a value over the same value.
/// Where a shader wrote in between, through a view nobody declared, the
/// shader's stays.
fn send_changed() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(feature = "diagnostics")]
        if crate::copystat::mode() != 0 {
            return false;
        }
        std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0")
    })
}

/// Since the last frame-rate line, of pages taken into copies in the
/// card's memory ([`send_changed`]): bytes compared, those of pages that
/// held the same, bytes to go up, and the runs they are.
static SEND: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

thread_local! {
    /// Of this thread's refreshes by the dwords that changed, since it was
    /// last set: pages compared, and those whose bytes did not differ at all
    /// (for `crate::cardall`'s line).
    static DWORD_PAGES: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// While set (by [`Shadow::take`]): each piece of 64 KiB a refresh by the
    /// dwords that changed compared goes into `DWORD_SEEN`, its first address
    /// and whether no byte of it changed (for `crate::cardall`'s count by
    /// piece, [`Shadow::count_pieces`]).
    static DWORD_RECORD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DWORD_SEEN: std::cell::RefCell<Vec<(usize, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// [`SEND`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn send_stats() -> [u64; 4] {
    [0, 1, 2, 3].map(|i| SEND[i].swap(0, Ordering::Relaxed))
}

/// Whether what shaders write in a copy in the card's memory that lies all
/// in write-combined title memory stays on the card (`VICTORY_WC_NO_BACK=1`;
/// off by default): nothing of it is declared written, so nothing is
/// compared, fetched or put into title memory ([`Shadow::gpu_writes`]).
///
/// The title asks for such memory (its protection's 0x400) for what its CPU
/// writes and does not read: 8,047 of the 8,106 pages a frame with a new
/// byte that landings put into title memory were of it (play-1796206151).
/// But it reads some of it: without a floor ([`wc_no_back_min`]) cutscenes
/// went near black in the sibling project (exposure read back stale). The
/// title's own writes still go up, only the dwords it changed
/// ([`Shadow::keep_stores`]).
fn wc_no_back() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_WC_NO_BACK") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WC_NO_BACK").is_some_and(|v| v == "1"))
}

/// The shortest copy [`wc_no_back`] leaves on the card
/// (`VICTORY_WC_NO_BACK_MIN_KB`, 1,024): smaller ones are what the title
/// reads back (exposure), and land as before.
fn wc_no_back_min() -> u64 {
    static MIN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("VICTORY_WC_NO_BACK_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1024) << 10
    })
}

/// Since the last landing line: declarations of shaders' writes left out
/// by [`wc_no_back`], and their bytes.
pub(crate) static WC_LEFT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// For the landing line: whether [`wc_no_back`] is on.
pub(crate) fn wc_no_back_on() -> bool {
    wc_no_back()
}

/// Whether what shaders wrote goes into title memory run by run
/// ([`put_changed`]; on by default, `VICTORY_EXACT_BACK=0` writes the whole
/// stretch from the first changed byte to the last, as before).
pub(crate) fn exact_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_EXACT_BACK").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line: pieces put back by [`put_changed`], the
/// writes they took, the bytes written, and the pieces whose runs were
/// joined over bytes that had not changed.
pub(crate) static PUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The dwords (of title memory from `at` on) where `merged` differs from
/// `title`, as (offset, bytes) in order, joined where at most `gap` bytes
/// lie between.
fn dword_runs(at: usize, title: &[u8], merged: &[u8], gap: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (from, n) in changed_runs(merged, title) {
        // Shaders write dwords: the whole of each.
        let lo = ((at + from) & !3).max(at) - at;
        let hi = ((at + from + n + 3) & !3).min(at + title.len()) - at;
        match runs.last_mut() {
            Some((a, len)) if lo <= *a + *len + gap => *len = (*len).max(hi - *a),
            _ => runs.push((lo, hi - lo)),
        }
    }
    runs
}

/// [`dword_runs`] with no gap, the fast way where it can be: a frame compares
/// 12 MB this way and finds 80,000 runs.
fn word_runs(at: usize, title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if at.is_multiple_of(4) && title.len().is_multiple_of(4) && title.len() == held.len() && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2, and the lengths are the same.
        return unsafe { word_runs_avx2(title, held) };
    }
    dword_runs(at, title, held, 0)
}

/// # Safety
/// AVX2, and two slices of one length, whole words.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn word_runs_avx2(title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    use std::arch::x86_64::*;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut push = |from: usize, len: usize| match runs.last_mut() {
        Some((a, n)) if *a + *n == from => *n += len,
        _ => runs.push((from, len)),
    };
    let n = title.len();
    let mut i = 0;
    while i + 256 <= n {
        let mut differ = 0u64;
        for k in 0..8 {
            // SAFETY: inside both slices (`i + 256 <= n`).
            let same = unsafe {
                _mm256_cmpeq_epi32(
                    _mm256_loadu_si256(title.as_ptr().add(i + 32 * k).cast()),
                    _mm256_loadu_si256(held.as_ptr().add(i + 32 * k).cast()),
                )
            };
            differ |= u64::from(!_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u8) << (8 * k);
        }
        while differ != 0 {
            let first = differ.trailing_zeros();
            let count = (differ >> first).trailing_ones();
            push(i + 4 * first as usize, 4 * count as usize);
            if first + count >= 64 {
                break;
            }
            differ &= u64::MAX << (first + count);
        }
        i += 256;
    }
    while i + 4 <= n {
        if title[i..i + 4] != held[i..i + 4] {
            push(i, 4);
        }
        i += 4;
    }
    runs
}

/// Whether [`Shadow::merge_under_writes`] puts the title's bytes into the
/// CPU's side of a copy in the card's memory as it compares, a block of 32
/// bytes where one of its words differs (`VICTORY_UNDER_FUSED=0`: the runs
/// are found first and copied one by one afterwards, as before). The same
/// bytes end up there: the words of a block that do not differ are equal.
/// In session play-1125-1724 a frame had 190,000 runs in 400 pages, each
/// a copy of a few bytes of its own.
fn under_fused() -> bool {
    crate::toggled!("VICTORY_UNDER_FUSED")
}

/// [`word_runs`], and every 32-byte block of `held` in which a word differs
/// takes `title`'s bytes (the words of the tail that differ, one by one):
/// `held` is `title` afterwards.
fn word_runs_put(at: usize, title: &[u8], held: &mut [u8]) -> Vec<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if at.is_multiple_of(4) && title.len().is_multiple_of(4) && title.len() == held.len() && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2, and the lengths are the same.
        return unsafe { word_runs_put_avx2(title, held) };
    }
    let runs = dword_runs(at, title, held, 0);
    for &(r, m) in &runs {
        held[r..r + m].copy_from_slice(&title[r..r + m]);
    }
    runs
}

/// # Safety
/// AVX2, and two slices of one length, whole words.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn word_runs_put_avx2(title: &[u8], held: &mut [u8]) -> Vec<(usize, usize)> {
    use std::arch::x86_64::*;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut push = |from: usize, len: usize| match runs.last_mut() {
        Some((a, n)) if *a + *n == from => *n += len,
        _ => runs.push((from, len)),
    };
    let n = title.len();
    let mut i = 0;
    while i + 256 <= n {
        let mut differ = 0u64;
        for k in 0..8 {
            let at = i + 32 * k;
            // SAFETY: inside both slices (`i + 256 <= n`).
            unsafe {
                let now = _mm256_loadu_si256(title.as_ptr().add(at).cast());
                let old = _mm256_loadu_si256(held.as_ptr().add(at).cast());
                let block = !_mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(now, old))) as u8;
                if block != 0 {
                    _mm256_storeu_si256(held.as_mut_ptr().add(at).cast(), now);
                }
                differ |= u64::from(block) << (8 * k);
            }
        }
        while differ != 0 {
            let first = differ.trailing_zeros();
            let count = (differ >> first).trailing_ones();
            push(i + 4 * first as usize, 4 * count as usize);
            if first + count >= 64 {
                break;
            }
            differ &= u64::MAX << (first + count);
        }
        i += 256;
    }
    while i + 4 <= n {
        if title[i..i + 4] != held[i..i + 4] {
            held[i..i + 4].copy_from_slice(&title[i..i + 4]);
            push(i, 4);
        }
        i += 4;
    }
    runs
}

/// Whether the pages of [`Shadow::merge_under_writes`] are compared on several
/// threads (`VICTORY_UNDER_WIDE=0`: on the submitting one).
fn under_wide() -> bool {
    crate::toggled!("VICTORY_UNDER_WIDE")
}

/// What shaders wrote goes into title memory from `at` on: `title` is what
/// was read there, `merged` the same with their bytes put in. Only the
/// dwords that differ are written. The whole stretch from the first changed
/// byte to the last was: between the read and the write the title's own
/// threads, or data streamed in, may have written the bytes between (a heap
/// holds what shaders write beside what the CPU does), and those writes were
/// undone. Beside running title threads (the relay) that is a piece of
/// memory going back in time now and then: runs pool1, blame1 and seriess2
/// ended in the title decoding garbage.
///
/// shortcut: a piece with very many runs has them joined over small gaps,
/// where the old race is left.
fn put_changed(at: usize, title: &[u8], merged: &[u8]) -> usize {
    // A compacted size answered at the builder's call stays: the builder's
    // own store of it lands frames later (`crate::bvh_sizes`). Near such
    // slots `keeping` holds their lock until the write below is done.
    let keeping = crate::bvh_sizes::keep_answers(at, title, merged);
    let merged = keeping.bytes().unwrap_or(merged);
    // `VICTORY_CARD_CLASS`: the bytes that change title memory, by class.
    if crate::cardclass::census() {
        crate::cardclass::moved_part(crate::cardclass::LANDED, at, title.len(), crate::cardclass::changed_bytes(title, merged));
    }
    let _write_guard = crate::watch::our_write_guard(at, title.len());
    crate::watch::landing(at, title.len());
    if !exact_back() {
        crate::host::write_mapped(at as *mut u8, merged.as_ptr(), merged.len());
        return merged.len();
    }
    if crate::safecopy::on() {
        PUT[0].fetch_add(1, Ordering::Relaxed);
        PUT[2].fetch_add(merged.len() as u64, Ordering::Relaxed);
        let since = crate::watch::changes();
        // SAFETY: title memory; a page of it that is not there fails the
        // put, and the rest is put page by page.
        if unsafe { crate::safecopy::put_changed(at as *mut u8, title, merged) } {
            return merged.len();
        }
        let mut from = 0;
        while from < merged.len() {
            let n = (4096 - (at + from) % 4096).min(merged.len() - from);
            let (was, now) = (&title[from..from + n], &merged[from..from + n]);
            // SAFETY: as above.
            let put = || unsafe { crate::safecopy::put_changed((at + from) as *mut u8, was, now) };
            // A page that is away only while the runtime changes a mapping
            // beside it gets its bytes when that is done.
            if !put() && !crate::watch::again_after_change(since, put) {
                crate::watch::lost("what shaders wrote", at + from, n);
            }
            from += n;
        }
        return merged.len();
    }
    let mut runs = dword_runs(at, title, merged, 0);
    if runs.len() > 64 {
        runs = dword_runs(at, title, merged, 32);
        PUT[3].fetch_add(1, Ordering::Relaxed);
    }
    let mut written = 0;
    for &(from, n) in &runs {
        crate::host::write_mapped((at + from) as *mut u8, merged[from..].as_ptr(), n);
        written += n;
    }
    PUT[0].fetch_add(1, Ordering::Relaxed);
    PUT[1].fetch_add(runs.len() as u64, Ordering::Relaxed);
    PUT[2].fetch_add(written as u64, Ordering::Relaxed);
    written
}

/// For `crate::land`'s measurement: a piece as [`Shadow::card_merge_relay`]
/// lands it without `VICTORY_LAND`: `n` bytes at `now`, `held` what the CPU's
/// side held, both the caller's alone.
#[cfg(test)]
pub(crate) fn land_as_before(start: usize, now: usize, held: usize, n: usize, title: &mut Vec<u8>) {
    // SAFETY: the caller's.
    let (gpu, held) = unsafe { (std::slice::from_raw_parts(now as *const u8, n), std::slice::from_raw_parts_mut(held as *mut u8, n)) };
    let Some(first) = first_difference(gpu, held) else {
        return;
    };
    let last = last_difference(gpu, held).unwrap_or(first);
    let n = last + 1 - first;
    title.clear();
    title.resize(n, 0);
    assert!(crate::host::read_into((start + first) as *const u8, title));
    let was = title.clone();
    if merge_piece(&gpu[first..=last], &mut held[first..=last], title) {
        put_changed(start + first, &was, title);
    }
}

#[cfg(test)]
mod merge_tests {
    use super::{PAGE, PIECE, back_piece, changed_runs, dword_runs, overlay, put_changed, word_runs, word_runs_put};

    /// A piece put back takes the GPU's bytes where the copy changed and
    /// the title's everywhere else, reads and writes title memory only from
    /// the first change to the last, and its scratch holds that stretch and
    /// no more: not the 64 KiB per range it once was.
    #[test]
    fn a_piece_put_back_reads_only_its_stretch() {
        let old: Vec<u8> = (0..PIECE).map(|i| (i * 7 + i / 251) as u8).collect();
        // The title wrote 7 and 40,000 since the snapshot; the GPU wrote 5,
        // 9 and 40,000 (the GPU's byte wins where both wrote).
        let mut title_memory = old.clone();
        title_memory[7] ^= 0x11;
        title_memory[40_000] ^= 0x22;
        let mut host = old.clone();
        for at in [5, 9] {
            host[at] ^= 0x33;
        }
        let gpu = host.clone();
        let mut scratch = Vec::new();
        let (mut mask, mut runs) = (Vec::new(), Vec::new());
        let mut asked = None;
        let read = |first: usize, into: &mut [u8]| {
            asked = Some((first, into.len()));
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((5, 5)));
        assert_eq!(asked, Some((5, 5)));
        let mut wanted = title_memory[5..10].to_vec();
        wanted[0] = gpu[5];
        wanted[4] = gpu[9];
        assert_eq!(scratch, wanted);
        assert_eq!(host[5..10], wanted);
        // Only the GPU's two bytes are written back (upstream #2009).
        assert_eq!(runs, [(0, 1), (4, 1)]);
        // The copy outside the stretch is left as it was.
        assert!(host[..5] == gpu[..5] && host[10..] == gpu[10..]);
        assert!(scratch.capacity() < PIECE / 2, "scratch of {} bytes for a stretch of 5", scratch.capacity());

        // Nothing differs: title memory is not read.
        let mut same = old.clone();
        assert_eq!(back_piece(&mut same, &old, &mut scratch, &mut mask, &mut runs, |_, _| unreachable!()), None);
        // Title memory not there: nothing to write, the copy unchanged.
        let mut host = gpu.clone();
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, _| false), None);
        assert!(host == gpu);
        // The GPU wrote what the title holds already: nothing to write.
        let mut title_memory = old.clone();
        title_memory[5] = gpu[5];
        title_memory[9] = gpu[9];
        let mut host = gpu.clone();
        let read = |first: usize, into: &mut [u8]| {
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), None);
        // A whole piece changed: the scratch grows to it.
        let mut host: Vec<u8> = old.iter().map(|b| !b).collect();
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, into| into.len() == PIECE), Some((0, PIECE)));
        assert_eq!(scratch.len(), PIECE);
    }

    /// A byte the shader and the title both changed while the GPU ran keeps
    /// the title's (the shader computed it from the copy's older data); a
    /// byte only the shader changed goes back, and only such bytes are in
    /// the runs to write (PalmVIDev e0b70476, upstream #2009).
    #[test]
    fn a_byte_both_changed_keeps_the_titles_and_only_gpu_bytes_are_written() {
        let old = vec![1u8, 2, 3, 4, 5, 6];
        let mut host = old.clone();
        host[1] = 20; // the GPU alone
        host[3] = 40; // both
        host[4] = 50; // the GPU alone
        let mut title_memory = old.clone();
        title_memory[3] = 44;
        title_memory[5] = 66; // the title alone
        let (mut scratch, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
        let read = |first: usize, into: &mut [u8]| {
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((1, 4)));
        assert_eq!(scratch, [20, 3, 44, 50], "the title's byte where both changed");
        assert_eq!(host[1..5], [20, 3, 44, 50], "the copy takes the result");
        assert_eq!(runs, [(0, 1), (3, 1)], "the GPU's bytes only");
    }


    /// What shaders wrote reaches a page that is away only while the runtime
    /// changes a mapping; a page that stays away loses it, and nothing else.
    #[test]
    fn a_put_waits_for_a_change_of_mapping() {
        let _one = crate::watch::one_test_at_a_time();
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: a reservation of ours, nothing of it committed.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(at, 0);
        put_changed(at, &[0; 64], &[3; 64]);
        let (began, wait) = std::sync::mpsc::channel();
        let change = std::thread::spawn(move || {
            let _changing = crate::watch::title_memory_remapping();
            began.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: the reservation's first page.
            assert!(!unsafe { VirtualAlloc(at as _, 4096, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        });
        wait.recv().unwrap();
        put_changed(at, &[0; 64], &[1; 64]);
        change.join().unwrap();
        // SAFETY: committed by now.
        assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, 64) }, [1; 64]);
        // SAFETY: our reservation.
        unsafe { VirtualFree(at as _, 0, MEM_RELEASE) };
    }

    /// A slot holding a compacted size answered at the builder's call
    /// (`crate::bvh_sizes`) keeps the answer when what shaders wrote, read
    /// before the answer went in, is put back over it with the builder's
    /// late store; the bytes around it are put. The hold over, the
    /// builder's next store is put.
    #[test]
    fn a_put_keeps_an_answered_slot() {
        let _one = crate::watch::one_test_at_a_time();
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        assert!(crate::safecopy::on());
        // SAFETY: memory of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        // SAFETY: committed above.
        let memory = || unsafe { std::slice::from_raw_parts(at as *const u8, 32) }.to_vec();
        // SAFETY: as above.
        unsafe {
            std::ptr::write_bytes(at as *mut u8, 0x11, 32);
            ((at + 8) as *mut u64).write(0x4000);
        }
        let hold = crate::bvh_sizes::TestHold::new(at as u64 + 8, 0x4000);
        let was = [0x11u8; 32];
        let mut merged = was;
        merged[4..8].fill(0x22);
        merged[8..16].copy_from_slice(&0x1800u64.to_le_bytes());
        merged[16..20].fill(0x22);
        put_changed(at, &was, &merged);
        let b = memory();
        assert_eq!(u64::from_le_bytes(b[8..16].try_into().unwrap()), 0x4000);
        assert!(b[4..8] == [0x22; 4] && b[16..20] == [0x22; 4] && b[20..] == [0x11; 12]);
        assert!(!hold.stands(), "its one store kept out");
        let mut next = b.clone();
        next[8..16].copy_from_slice(&0x2800u64.to_le_bytes());
        put_changed(at, &b, &next);
        assert_eq!(memory(), next);
        drop(hold);
        // SAFETY: our allocation.
        unsafe { VirtualFree(at as _, 0, MEM_RELEASE) };
    }

    /// Whole dwords around every changed byte and no other, whatever the
    /// alignment; small gaps joined only when asked.
    #[test]
    fn dword_runs_hold_the_dwords_that_changed() {
        let title: Vec<u8> = (0..200u32).map(|i| (i * 7 + 3) as u8).collect();
        for at in [0x1000usize, 0x1001, 0x1002, 0x1003] {
            for changes in [vec![0], vec![199], vec![5, 6], vec![8, 12, 40, 41, 43, 120]] {
                let mut merged = title.clone();
                for &c in &changes {
                    merged[c] ^= 0x55;
                }
                let runs = dword_runs(at, &title, &merged, 0);
                let held: Vec<usize> = runs.iter().flat_map(|&(a, n)| a..a + n).collect();
                let mut expect: Vec<usize> = (0..200).filter(|i| changes.iter().any(|c| (at + c) / 4 == (at + i) / 4)).collect();
                expect.dedup();
                assert_eq!(held, expect, "{at:#x} {changes:?}");
                let joined = dword_runs(at, &title, &merged, 32);
                assert!(joined.len() <= runs.len());
                assert!(runs.iter().all(|r| joined.iter().any(|j| j.0 <= r.0 && r.0 + r.1 <= j.0 + j.1)));
            }
        }
        assert!(dword_runs(0, &title, &title, 0).is_empty());
    }

    /// The runs hold exactly the bytes that differ: putting them into the
    /// old bytes gives the new ones, and no run holds an equal byte.
    /// What looking at a page that did not change costs, against the look
    /// eight bytes at a time that it was (a frame has some 250 of them, on
    /// the submitting thread). Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn runs_of_equal_pages() {
        let (a, b) = (vec![7u8; 64 << 10], vec![7u8; 64 << 10]);
        let eights = || {
            let (now, was) = (std::hint::black_box(&a), std::hint::black_box(&b));
            let mut i = 0;
            while i + 8 <= now.len() && now[i..i + 8] == was[i..i + 8] {
                i += 8;
            }
            std::hint::black_box(i);
        };
        let best = |f: &dyn Fn()| {
            (0..500)
                .map(|_| {
                    let t = std::time::Instant::now();
                    f();
                    t.elapsed().as_secs_f64() * 1e6
                })
                .fold(f64::MAX, f64::min)
        };
        let runs = || drop(std::hint::black_box(changed_runs(std::hint::black_box(&a), std::hint::black_box(&b))));
        println!("64 KiB that are the same: {:.1} us by eights, {:.1} us now", best(&eights), best(&runs));
    }

    #[test]
    fn word_runs_put_finds_the_word_runs_and_puts_the_title_in() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..300 {
            let n = [PAGE, 4096, 256, 260, 4, 0, 1000][round % 7];
            let held: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let mut title = held.clone();
            // Sparse words, dense stretches, single bytes of words.
            let changes = (next() % 600) as usize;
            for _ in 0..changes.min(n) {
                let at = (next() as usize) % n.max(1);
                let len = [1, 3, 4, 40, 300][(next() % 5) as usize].min(n - at);
                for b in &mut title[at..at + len] {
                    *b = b.wrapping_add(1 + (next() % 255) as u8);
                }
            }
            let want = word_runs(0, &title, &held);
            let mut merged = held.clone();
            let runs = word_runs_put(0, &title, &mut merged);
            assert_eq!(runs, want, "round {round}");
            assert_eq!(merged, title, "round {round}");
            // At most this many runs of more than 256 bytes (the page's
            // copies of their own, `merge_page_under_writes`).
            assert!(runs.iter().filter(|r| r.1 > 256).count() <= n / 260 + 1, "round {round}");
        }
    }

    #[test]
    fn word_runs_are_the_dword_runs() {
        let mut seed = 7u32;
        let mut random = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        for round in 0..200 {
            let n = 4 * (random() as usize % 400);
            let was: Vec<u8> = (0..n).map(|_| random() as u8).collect();
            let mut now = was.clone();
            for _ in 0..random() % 200 {
                if n == 0 {
                    break;
                }
                let at = random() as usize % n;
                let len = (random() as usize % 24).min(n - at);
                for b in &mut now[at..at + len] {
                    *b = random() as u8;
                }
            }
            assert_eq!(word_runs(0x1000, &now, &was), dword_runs(0x1000, &now, &was, 0), "round {round}");
        }
    }

    #[test]
    fn a_forward_puts_only_what_the_copy_changed() {
        let old = [1u8, 2, 3, 4, 5, 6];
        let bytes = [1u8, 9, 3, 8, 7, 6];
        // The reader holds title memory as it was, but for a byte the title
        // wrote since (index 0) and one it holds already (index 3).
        let mut here = [0u8, 2, 3, 8, 5, 6];
        assert_eq!(overlay(&mut here, &bytes, &old), (2, 1));
        // Where the copy left the bytes as they were, the reader keeps its
        // own (the title's later write at 0 is not undone).
        assert_eq!(here, [0, 9, 3, 8, 7, 6]);
        // A later copy over the same bytes, prepared while title memory still
        // held `old`, put after it: its bytes win where it changed anything,
        // as the landings leave title memory.
        let later = [1u8, 9, 4, 8, 7, 6];
        assert_eq!(overlay(&mut here, &later, &old), (1, 3));
        assert_eq!(here, [0, 9, 4, 8, 7, 6]);
        // Of another length nothing is put.
        assert_eq!(overlay(&mut [], &later, &old), (0, 0));
    }

    #[test]
    fn changed_runs_are_exactly_the_bytes_that_differ() {
        let was: Vec<u8> = (0..300u32).map(|i| (i * 13 + 5) as u8).collect();
        for changes in [vec![], vec![0], vec![299], vec![7, 8, 9], vec![7, 9], vec![15, 16, 17, 23, 24, 64, 65, 66, 67, 68, 69, 70, 71, 72, 298, 299]] {
            let mut now = was.clone();
            for &at in &changes {
                now[at] ^= 0x41;
            }
            let runs = changed_runs(&now, &was);
            let mut put = was.clone();
            let mut held = Vec::new();
            for &(at, n) in &runs {
                assert!(n > 0);
                put[at..at + n].copy_from_slice(&now[at..at + n]);
                held.extend(at..at + n);
            }
            assert_eq!(put, now, "{changes:?}");
            assert_eq!(held, changes, "{changes:?}");
            // Runs do not touch: two that did would be one.
            assert!(runs.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0), "{changes:?}");
        }
        assert!(changed_runs(&[], &[]).is_empty());
    }
}

/// Host copies alive (also those only a list, a descriptor pass or a
/// snapshot still holds) and the bytes of title memory they copy.
static LIVE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

impl Drop for Shadow {
    fn drop(&mut self) {
        // Copied ahead and let go before any refresh looked at it: work the
        // kept threads did for nothing ([`ahead_line`]). (A copy of streamed
        // bytes, [`copy_streamed`], is not counted there.)
        if *self.ahead.get_mut() == AHEAD_DONE && !*self.ahead_streamed.get_mut() {
            AHEAD[A_WASTED].fetch_add(1, Ordering::Relaxed);
            AHEAD[A_WASTED_BYTES].fetch_add(*self.ahead_bytes.get_mut(), Ordering::Relaxed);
        }
        if self.place.is_some() {
            // Never counted with the copies (`Shadow::placed`).
            crate::inplace::gone(self.window, self.len);
            return;
        }
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(self.len, Ordering::Relaxed);
        if self.kept.get_mut().unwrap_or_else(|e| e.into_inner()).1 {
            KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        }
        let window = self.window;
        if self.mapped {
            WINDOW_MAPPED_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        }
        // A window's buffer of ours alone: kept for the next window of its
        // length, if nothing else holds it ([`window_pool_on`]); a title
        // buffer's or a view's own bytes' with [`pool_kinds`].
        if self.pool != PoolKind::None && self.card.is_none() && !self.mapped && !self.data.is_null() && window_pool_on() {
            let width = self.width();
            window_pool_give(self.pool, &self.buffer, self.data, width);
        }
        if let Some(card) = &mut self.card {
            if window {
                WINDOW_CARD_BYTES.fetch_sub(card.size, Ordering::Relaxed);
            } else {
                CARD_BYTES[0].fetch_sub(card.size, Ordering::Relaxed);
            }
            if card.before.get_mut().unwrap_or_else(|e| e.into_inner()).is_some() {
                CARD_BYTES[1].fetch_sub(card_hash_bytes(card.size), Ordering::Relaxed);
            }
        }
    }
}

/// Whether a copy's snapshot is kept from one submission to the next and
/// only the pieces that changed in between are taken again
/// (`VICTORY_KEEP_SNAPSHOTS=1`; off by default).
///
/// A snapshot is the copy's bytes before a submission, to find what its
/// shaders wrote. Taken anew for every submission it is 1,050 MB of copying
/// a frame (72-86 ms in gameplay, runs 61 and 62) for buffers of which
/// 100 MB changed. Kept, a piece of it is taken again only after something
/// changed the copy there: a refresh from title memory ([`Shadow::copy`]),
/// shader writes found after a submission, or the bytes put back then
/// ([`Shadow::copy_back`]).
///
/// What it assumes, and why it is not on by default: that nothing else
/// writes a copy. A shader that writes a buffer through a view we did not
/// declare as written (we declare the unordered-access views of shaders
/// that can store) changes the copy unseen; with a fresh snapshot that
/// write is simply never put back, with a kept one it would be taken for a
/// write of a later submission and put back then, over whatever the title
/// wrote there since.
fn keeps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_SNAPSHOTS").is_some_and(|v| v == "1"))
}

/// Bytes of the snapshots kept, and the most that may be.
static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);
/// `VICTORY_KEEP_SNAPSHOTS_MB`, 256 unless set (it was 768: run 80, with
/// kept snapshots beside copies in the card's memory, ran the PC out of
/// memory in 27 s; kept snapshots are the PC's memory, all of it resident).
fn kept_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_KEEP_SNAPSHOTS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256) << 20
    })
}

/// The 64 KiB pieces, cut at multiples of 64 KiB of title memory, that
/// hold offsets `[from, to)` of a copy of memory from `start` on
/// (`from < to`); piece 0 holds offset 0.
fn pieces_of(start: usize, from: usize, to: usize) -> std::ops::Range<usize> {
    let first = start / PIECE;
    (start + from) / PIECE - first..(start + to - 1) / PIECE - first + 1
}

/// The offsets that piece `piece` holds of a copy of `len` bytes of memory
/// from `start` on.
fn piece_at(start: usize, len: usize, piece: usize) -> (usize, usize) {
    let first = start / PIECE;
    let lo = ((first + piece) * PIECE).saturating_sub(start);
    let hi = ((first + piece + 1) * PIECE - start).min(len);
    (lo, hi)
}

#[cfg(test)]
mod piece_tests {
    use super::{PIECE, piece_at, pieces_of};

    /// The pieces cover a copy without gaps, each cut where the compare
    /// cuts (at multiples of 64 KiB of title memory).
    #[test]
    fn pieces_cover_the_copy_as_the_compare_cuts_it() {
        for start in [0usize, 1, 4096, PIECE - 1, PIECE, PIECE + 77, 5 * PIECE + 12345] {
            for len in [1usize, 100, PIECE - 1, PIECE, PIECE + 1, 3 * PIECE + 500] {
                let count = pieces_of(start, 0, len).end;
                let mut at = 0;
                for piece in 0..count {
                    let (lo, hi) = piece_at(start, len, piece);
                    assert_eq!(lo, at, "{start} {len} {piece}");
                    // As `Shadow::differing` cuts: to the next multiple.
                    let n = (PIECE - (start + at) % PIECE).min(len - at);
                    assert_eq!(hi, at + n, "{start} {len} {piece}");
                    assert_eq!(pieces_of(start, lo, hi), piece..piece + 1);
                    assert_eq!(pieces_of(start, hi - 1, hi), piece..piece + 1);
                    at = hi;
                }
                assert_eq!(at, len, "{start} {len}");
                assert_eq!(pieces_of(start, 0, len), 0..count);
            }
        }
    }
}

/// The pages of `[a, e)` (title addresses, `a < e`) that a copy whose
/// first page is `base` must take from title memory before it holds the
/// title's bytes: those it never took (`copied` 0), whether or not the
/// title wrote them since tracking began, and those `written` (as
/// `crate::watch::writes` gives it, by page in order) shows written after
/// the copy took them. As [`Shadow::copy_stale`] decides it.
///
/// [`Shadow::stale_under_writes`] and [`Shadow::merge_under_writes`] looked
/// at `written` alone, so a page of a range shaders may be writing that the
/// copy never took, and the title had not written lately, was neither
/// merged nor a reason to settle; the refresh leaves such ranges alone, and
/// shaders read zeros there (fxceless/victory-fork#206: missing geometry
/// with `VICTORY_LATE_WAIT`/`VICTORY_RELAY`).
fn stale_pages_in(base: usize, copied: &[u64], a: usize, e: usize, written: &[(usize, u64)]) -> Vec<usize> {
    (a / PAGE..e.div_ceil(PAGE))
        .filter(|&page| page >= base)
        .filter(|&page| match copied.get(page - base) {
            None => false,
            Some(0) => true,
            Some(&at) => written
                .binary_search_by_key(&page, |&(p, _)| p)
                .is_ok_and(|i| written[i].1 > at),
        })
        .collect()
}

/// `runs` (from, to, whether the copy held it before), cut in those of pages
/// held before (`pages`: page number and asking, in order) to the parts of
/// each page that were written since (`parts`: a bit for each 4 KiB).
fn by_parts(runs: Vec<(usize, usize, bool)>, pages: &[(usize, u64)], parts: &[u16]) -> Vec<(usize, usize, bool)> {
    const PART: usize = PAGE / 16;
    if parts.iter().all(|&p| p == u16::MAX) {
        return runs;
    }
    let mut out: Vec<(usize, usize, bool)> = Vec::with_capacity(runs.len() + pages.len());
    let mut pages = pages.iter().zip(parts).peekable();
    for (from, to, known) in runs {
        if !known {
            out.push((from, to, known));
            continue;
        }
        while let Some((&(page, _), &parts)) = pages.next_if(|((page, _), _)| page * PAGE < to) {
            for k in (0..16).filter(|k| parts >> k & 1 != 0) {
                let (a, b) = ((page * PAGE + k * PART).max(from), (page * PAGE + (k + 1) * PART).min(to));
                if a >= b {
                    continue;
                }
                match out.last_mut() {
                    Some((_, end, true)) if *end == a => *end = b,
                    _ => out.push((a, b, true)),
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod landing_tests {
    use super::{KERNEL_PAGE, Shadow};

    /// A page that only a landing wrote is not sent up again; one the title
    /// wrote too is, and so is every page no landing was noted in.
    #[test]
    fn what_a_landing_wrote_is_not_sent_up_again() {
        assert!(crate::safecopy::on());
        // Compared through a buffer of ours, and where it is.
        for in_place in [false, true] {
            const PAGES: usize = 6;
            let room = vec![7u8; (PAGES + 1) * KERNEL_PAGE];
            let title = room.as_ptr() as usize;
            let title = title.next_multiple_of(KERNEL_PAGE);
            let mut side = vec![7u8; PAGES * KERNEL_PAGE];
            let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
            let write = |page: usize| {
                // SAFETY: in `room`.
                unsafe { ((title + page * KERNEL_PAGE + 9) as *mut u8).write_volatile(8) }
            };
            let page = |from: usize, to: usize| (title + from * KERNEL_PAGE, title + to * KERNEL_PAGE);
            copy.note_landing(KERNEL_PAGE, 4 * KERNEL_PAGE);
            // Page 2: the title's too.
            write(2);
            let (from, to) = page(0, 6);
            copy.take_landed_with(from, to, in_place);
            let mut dirty = copy.take_dirty();
            dirty.sort_unstable();
            let part = |a: usize, b: usize| (a * KERNEL_PAGE, b * KERNEL_PAGE);
            assert_eq!(super::joined(dirty), [part(0, 1), part(2, 3), part(4, 6)], "in place {in_place}");
            assert_eq!(side[2 * KERNEL_PAGE + 9], 8, "in place {in_place}");
            // Looked at: from here on as any other.
            let (from, to) = page(1, 2);
            copy.take_landed_with(from, to, in_place);
            assert_eq!(copy.take_dirty(), [part(1, 2)], "in place {in_place}");
            // In part: looked at again when the rest is.
            copy.note_landing(3 * KERNEL_PAGE, 3 * KERNEL_PAGE + 1);
            let (from, to) = page(3, 4);
            copy.take_landed_with(from, from + 100, in_place);
            copy.take_landed_with(from, to, in_place);
            assert_eq!(copy.take_dirty(), [], "in place {in_place}");
            // A byte in a page looked at in part, and in one of a length
            // that is no whole records: taken all the same.
            copy.note_landing(4 * KERNEL_PAGE, 5 * KERNEL_PAGE);
            write(4);
            let (from, _) = page(4, 5);
            copy.take_landed_with(from, from + 100, in_place);
            assert_eq!(copy.take_dirty(), [(4 * KERNEL_PAGE, 4 * KERNEL_PAGE + 100)], "in place {in_place}");
            assert_eq!(side[4 * KERNEL_PAGE + 9], 8, "in place {in_place}");
            drop(room);
        }
    }

    /// A landed page that is not there reads as zeros, compared in place or
    /// not: the copy takes them where it held other bytes, and sends
    /// nothing where it held zeros.
    #[test]
    fn a_landed_page_not_there_reads_as_zeros() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc};
        assert!(crate::safecopy::on());
        for in_place in [false, true] {
            // Pages 0 and 2 there, 1 not. (Kept: a copy of it stays.)
            // SAFETY: a reservation of our own, two of its pages committed.
            let title = unsafe {
                let title = VirtualAlloc(std::ptr::null(), 3 * KERNEL_PAGE, MEM_RESERVE, PAGE_NOACCESS) as usize;
                assert_ne!(title, 0);
                assert!(!VirtualAlloc(title as _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE).is_null());
                assert!(!VirtualAlloc((title + 2 * KERNEL_PAGE) as _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE).is_null());
                title
            };
            let mut side = vec![0u8; 3 * KERNEL_PAGE];
            side[KERNEL_PAGE + 5] = 3;
            let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
            copy.note_landing(0, 3 * KERNEL_PAGE);
            copy.take_landed_with(title, title + 3 * KERNEL_PAGE, in_place);
            assert_eq!(copy.take_dirty(), [(KERNEL_PAGE, 2 * KERNEL_PAGE)], "in place {in_place}");
            assert_eq!(side[KERNEL_PAGE + 5], 0, "in place {in_place}");
        }
    }
}

#[cfg(test)]
mod census_tests {
    use super::{
        C_FIRST, C_PARTS, C_SOFT, C_VIEW_GUARDED, C_VIEW_OPEN, ECHO_CHECK, ECHO_COMPARE, ECHO_COUNT, ECHO_SKIP, KERNEL_PAGE, QUIET_COUNT,
        QUIET_SKIP, Shadow, census_of, census_reason, differing_runs, echo_choice, echo_quiet_of, same_parts,
    };
    use std::sync::atomic::Ordering;

    /// `VICTORY_SOFT_WALK`: off unless `verify` or `1`.
    #[test]
    fn the_walk_is_off_unless_set() {
        use crate::watch::soft_walk_of;
        assert_eq!(soft_walk_of(None), 0);
        assert_eq!(soft_walk_of(Some("0")), 0);
        assert_eq!(soft_walk_of(Some("yes")), 0);
        assert_eq!(soft_walk_of(Some(" verify ")), 1);
        assert_eq!(soft_walk_of(Some("1")), 2);
    }

    /// `VICTORY_TABLE_COMPARE`: the parts that differ, adjacent ones joined,
    /// a short last part included; writing them makes the copy the title's.
    #[test]
    fn only_the_parts_that_differ_are_written() {
        let title: Vec<u8> = (0..10 * 4 + 3).map(|i| i as u8).collect();
        let mut held = title.clone();
        assert!(differing_runs(&title, &held, 4).is_empty());
        held[1] ^= 1; // part 0
        held[8] ^= 1; // part 2
        held[13] ^= 1; // part 3
        held[42] ^= 1; // the short last part, 40..43
        let runs = differing_runs(&title, &held, 4);
        assert_eq!(runs, vec![(0, 4), (8, 16), (40, 43)]);
        for &(a, b) in &runs {
            held[a..b].copy_from_slice(&title[a..b]);
        }
        assert_eq!(held, title);
    }

    /// `VICTORY_COPY_CENSUS` and `VICTORY_ECHO_QUIET`: off unless set.
    #[test]
    fn the_switches_are_off_unless_set() {
        assert_eq!(census_of(None), 0);
        assert_eq!(census_of(Some("0")), 0);
        assert_eq!(census_of(Some(" 4 ")), 4);
        assert_eq!(census_of(Some("many")), 0);
        assert_eq!(echo_quiet_of(None), 0);
        assert_eq!(echo_quiet_of(Some("0")), 0);
        assert_eq!(echo_quiet_of(Some("count")), QUIET_COUNT);
        assert_eq!(echo_quiet_of(Some("1")), QUIET_SKIP);
        assert_eq!(echo_quiet_of(Some("yes")), 0);
    }

    /// Why a page is taken again: parts before all; then the table's
    /// stamp; then view memory guarded again or left open; a private page
    /// written whole is the kernel's.
    #[test]
    fn a_page_taken_again_has_one_reason() {
        let whole = u16::MAX;
        assert_eq!(census_reason(0b11, true, true, true), C_PARTS);
        assert_eq!(census_reason(whole, true, true, true), C_SOFT);
        assert_eq!(census_reason(whole, false, true, true), C_VIEW_GUARDED);
        assert_eq!(census_reason(whole, false, true, false), C_VIEW_OPEN);
        assert_eq!(census_reason(whole, false, false, false), C_PARTS);
        assert_ne!(C_FIRST, C_PARTS);
    }

    /// The bytes of the parts alike in both, a short last part too.
    #[test]
    fn parts_alike_are_counted_by_their_bytes() {
        let held = vec![1u8; 10];
        let mut title = held.clone();
        assert_eq!(same_parts(&title, &held, 4), 10);
        title[5] = 2;
        assert_eq!(same_parts(&title, &held, 4), 6);
        title[9] = 2;
        assert_eq!(same_parts(&title, &held, 4), 4);
    }

    /// Off, or a copy the title wrote lately: compared. Counting: compared
    /// and counted. Skipping: one refresh in `check` compares.
    #[test]
    fn a_quiet_copy_is_compared_one_refresh_in_check() {
        assert_eq!(echo_choice(0, 1000, 120, 1, 8), ECHO_COMPARE);
        assert_eq!(echo_choice(QUIET_SKIP, 119, 120, 1, 8), ECHO_COMPARE);
        assert_eq!(echo_choice(QUIET_COUNT, 120, 120, 1, 8), ECHO_COUNT);
        assert_eq!(echo_choice(QUIET_SKIP, 120, 120, 0, 8), ECHO_CHECK);
        assert_eq!(echo_choice(QUIET_SKIP, 120, 120, 1, 8), ECHO_SKIP);
        assert_eq!(echo_choice(QUIET_SKIP, 120, 120, 16, 8), ECHO_CHECK);
        assert_eq!(echo_choice(QUIET_SKIP, 120, 120, 3, 1), ECHO_CHECK);
    }

    /// A skipped refresh leaves the landed pages unread and owed, the copy
    /// and what goes up as they were; compared later, a byte of the
    /// title's is taken and goes up.
    #[test]
    fn landed_pages_skipped_are_owed_and_compared_later() {
        const PAGES: usize = 4;
        let room = vec![7u8; (PAGES + 1) * KERNEL_PAGE];
        let title = (room.as_ptr() as usize).next_multiple_of(KERNEL_PAGE);
        let mut side = vec![7u8; PAGES * KERNEL_PAGE];
        let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
        copy.note_landing(KERNEL_PAGE, 3 * KERNEL_PAGE);
        // SAFETY: in `room`.
        unsafe { ((title + 2 * KERNEL_PAGE + 9) as *mut u8).write_volatile(8) };
        copy.echo_now.store(ECHO_SKIP, Ordering::Relaxed);
        copy.take_landed_with(title + KERNEL_PAGE, title + 3 * KERNEL_PAGE, true);
        copy.echo_now.store(ECHO_COMPARE, Ordering::Relaxed);
        assert_eq!(copy.take_dirty(), []);
        assert_eq!(side[2 * KERNEL_PAGE + 9], 7);
        let owed = std::mem::take(&mut *copy.echo_owed.lock().unwrap());
        assert_eq!(owed, [(title + KERNEL_PAGE, title + 3 * KERNEL_PAGE)]);
        for in_place in [true, false] {
            let mut buffer = Vec::new();
            let new: u64 = owed.iter().map(|&(a, b)| copy.echo_run(a, b, in_place, &mut buffer)).sum();
            if in_place {
                assert_eq!(new, KERNEL_PAGE as u64);
                assert_eq!(copy.take_dirty(), [(2 * KERNEL_PAGE, 3 * KERNEL_PAGE)]);
                assert_eq!(side[2 * KERNEL_PAGE + 9], 8);
            } else {
                // (Taken already: as it was.)
                assert_eq!(new, 0);
                assert_eq!(copy.take_dirty(), []);
            }
        }
        drop(room);
    }
}

#[cfg(test)]
mod taken_views_tests {
    use super::{TAKEN_VIEWS_MOST, recent_slot, taken_views_of};

    /// `VICTORY_TAKEN_VIEWS`: 2 unless set, between 2 and the most.
    #[test]
    fn the_switch_keeps_two_to_the_most() {
        assert_eq!(taken_views_of(None), 2, "as before");
        assert_eq!(taken_views_of(Some(" 16 ")), 16);
        assert_eq!(taken_views_of(Some("1")), 2);
        assert_eq!(taken_views_of(Some("99")), TAKEN_VIEWS_MOST);
        assert_eq!(taken_views_of(Some("many")), 2);
    }

    /// A range again goes into its own slot; a new one into the oldest
    /// other than the longest's (slot 1); the empty ones first.
    #[test]
    fn a_new_range_takes_its_own_slot_or_the_oldest() {
        let mut slots = [(0usize, 0usize, 0u64); 4];
        slots[0] = (10, 20, 5);
        slots[1] = (0, 100, 1);
        assert_eq!(recent_slot(&slots, 30, 40), 2, "an empty slot");
        slots[2] = (30, 40, 6);
        slots[3] = (50, 60, 7);
        assert_eq!(recent_slot(&slots, 30, 40), 2, "the same range: its slot");
        assert_eq!(recent_slot(&slots, 70, 80), 0, "the oldest, never the longest's");
        assert_eq!(recent_slot(&slots, 0, 100), 0, "the longest's range is no recent one");
    }
}

#[cfg(test)]
mod parts_tests {
    use super::{PAGE, by_parts};

    #[test]
    fn runs_are_cut_to_the_parts_written() {
        const P: usize = PAGE / 16;
        let at = |page: usize, part: usize| page * PAGE + part * P;
        // Pages 10 and 11 again (from the middle of 10's part 1 on), 12
        // never taken, 14 again.
        let runs = vec![
            (at(10, 1) + 100, at(12, 0), true),
            (at(12, 0), at(13, 0), false),
            (at(14, 0), at(14, 9) + 7, true),
        ];
        let pages = [(10, 5), (11, 5), (14, 6)];
        assert_eq!(by_parts(runs.clone(), &pages, &[u16::MAX; 3]), runs);
        assert_eq!(
            by_parts(runs, &pages, &[0b1000_0000_0000_0011, 0b11, 0b10_0000_0000]),
            [
                (at(10, 1) + 100, at(10, 2), true),
                (at(10, 15), at(11, 2), true),
                (at(12, 0), at(13, 0), false),
                (at(14, 9), at(14, 9) + 7, true),
            ]
        );
    }
}

#[cfg(test)]
mod stale_tests {
    use super::*;

    #[test]
    fn pages_never_taken_are_stale_written_or_not() {
        let base = 0x100;
        let copied = [5, 0, 5, 5];
        let at = |page: usize| page * PAGE;
        // Page 0x101 was never taken; page 0x102 was written after it was
        // taken, page 0x103 before.
        let written = [(0x102, 6), (0x103, 4)];
        assert_eq!(stale_pages_in(base, &copied, at(0x100), at(0x104), &written), [0x101, 0x102]);
        // Part of a page counts as the page; pages outside the copy do not.
        assert_eq!(stale_pages_in(base, &copied, at(0x101) + 8, at(0x101) + 16, &[]), [0x101]);
        assert!(stale_pages_in(base, &copied, at(0x104), at(0x106), &[(0x104, 9)]).is_empty());
    }
}

/// Copies of windows outside buffers let go since the start, and their
/// bytes; and how often the caches of made views were begun anew for want
/// of memory ([`let_go_idle`]).
static LET_GO: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// For the memory line: the windows let go since the start and their
/// bytes, and of the bytes of the windows alive, how many lie between the
/// lowest and the highest address ever asked for in each.
#[cfg(feature = "diagnostics")]
pub(crate) fn windows() -> [u64; 4] {
    let asked: u64 = {
        let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        loose
            .iter()
            .filter(|(key, s)| own_key(key, s))
            .map(|(_, s)| {
                let low = s.asked[0].load(Ordering::Relaxed);
                let high = s.asked[1].load(Ordering::Relaxed);
                high.saturating_sub(low)
            })
            .sum()
    };
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed), asked, LET_GO[2].load(Ordering::Relaxed)]
}

/// For the memory line, of the windows alive: the bytes of their pages
/// ever copied from title memory (the rest of each window is memory the
/// host zeroed and nothing read: what a window made no bigger than what is
/// read would not hold); the windows a descriptor slot shows and their
/// bytes (they stay until the title writes the slot again); the windows a
/// list or a pass over the heap holds and their bytes; the windows asked
/// for without a length (root views, which keep the 4 MiB grid) and their
/// bytes; and the window grid in bytes ([`window`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn window_use() -> [u64; 8] {
    let mut out = [0u64; 8];
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    // Each window once, under its own key; held when more than its keys
    // hold it (`window_reuse`).
    for (_, s) in loose.iter().filter(|(key, s)| own_key(key, s)) {
        let copied = s.copied.lock().unwrap_or_else(|e| e.into_inner());
        let pages = copied.iter().filter(|&&at| at != 0).count() as u64;
        out[0] += (pages * PAGE as u64).min(s.len);
        if crate::host::references(&s.buffer) > 1 {
            out[1] += 1;
            out[2] += s.len;
        }
        if Arc::strong_count(s) > keys_of(&loose, s).len() {
            out[3] += 1;
            out[4] += s.len;
        }
        if s.unsized_asks.load(Ordering::Relaxed) > 0 {
            out[5] += 1;
            out[6] += s.len;
        }
    }
    out[7] = window();
    out
}

/// For the ledger's line (`crate::vram::tick`): the windows outside buffers
/// alive and their bytes, and of those bytes about how many smaller windows
/// would leave out: below the lowest ask of a window asked for without a
/// length, with tails ([`tails`], from the ask's [`TAIL_STEP`]); outside the
/// 1 MiB steps around what was asked for in the others, on a 1 MiB grid
/// ([`window`]). An estimate from the asks so far, with either on or not.
pub(crate) fn window_trim() -> [u64; 4] {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    let mut out = [0u64; 4];
    for (&(start, len), s) in loose.iter().filter(|(key, s)| own_key(key, s)) {
        out[0] += 1;
        out[1] += len;
        let (low, end) = (s.asked[0].load(Ordering::Relaxed), s.asked[1].load(Ordering::Relaxed));
        let unsized_ask = s.unsized_asks.load(Ordering::Relaxed) > 0;
        let [tail, grid] = trimmed(start, len, low, end, unsized_ask);
        out[2] += tail;
        out[3] += grid;
    }
    out
}

/// [`window_trim`] for one window of `len` bytes at `start` asked for from
/// `low` to `end`: what a tail would leave out (`unsized_ask`) and what a
/// 1 MiB grid would (otherwise).
fn trimmed(start: u64, len: u64, low: u64, end: u64, unsized_ask: bool) -> [u64; 2] {
    const GRID: u64 = 1 << 20;
    if low >= end || low < start || end > start + len {
        return [0, 0];
    }
    if unsized_ask {
        [(low & !(TAIL_STEP - 1)).saturating_sub(start), 0]
    } else {
        let (from, to) = (low & !(GRID - 1), end.next_multiple_of(GRID).min(start + len));
        [0, len.saturating_sub(to.saturating_sub(from.max(start)))]
    }
}

/// With more than this many bytes of windows, those unused for
/// [`window_idle_s`] go (the default of [`windows_many`]).
pub(crate) const WINDOWS_MANY: u64 = 4 << 30;

/// With more than this many bytes of windows, those unused for
/// [`window_idle_s`] go (`VICTORY_WINDOWS_MANY_MB`, 4096 as before). Each is
/// the PC's memory shared with the card (ledger: "shared buffers made at"
/// [`loose`]): 2,864 MB in 694 windows at the end of a ray-traced run of
/// seven minutes, and so under the 4 GB nothing idle went. A lower bound
/// lets more go, a few at a time ([`WINDOWS_A_TURN`]); one asked for again
/// is made anew on the thread that asks for it.
pub(crate) fn windows_many() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_WINDOWS_MANY_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(WINDOWS_MANY, |mb| mb << 20)
    })
}

/// How long a window must have been unused to go while there are more than
/// [`WINDOWS_MANY`] bytes of them, in seconds (`VICTORY_WINDOW_IDLE_S`, 60;
/// 0: by free memory alone, as before). With 12 GB of the PC's memory free
/// nothing went for five minutes: in the four of
/// play-20261128-164643-fast-softpages none of 1,815 windows (8,368 MB) did.
pub(crate) fn window_idle_s() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("VICTORY_WINDOW_IDLE_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(60))
}

/// What [`window_idle_s`] lets go is bounded. A window asked for again is
/// made on the thread that asks (a draw's): a buffer made, 1 to 3 ms, and up
/// to [`WINDOW`] copied from title memory, about half a millisecond; and
/// each letting go makes the threads' remembered windows ask the map anew.
/// So at most this many go at a time, this far apart; and when more than
/// [`RETAKEN_MOST`] of them were asked for again within ten seconds (the
/// player went back to where they are used), none goes for a minute. Going
/// back costs at worst the making of what was let go until then.
const WINDOWS_A_TURN: usize = 8;
const WINDOWS_TURN_MS: u64 = 2_000;
const RETAKEN_MOST: usize = 8;

/// The windows [`window_idle_s`] let go, when each did (ms), and when such
/// were asked for again lately; until when none goes.
#[derive(Default)]
struct Ruled {
    gone: std::collections::HashMap<(u64, u64), u64>,
    again: std::collections::VecDeque<u64>,
    last: u64,
    paused: u64,
}

impl Ruled {
    /// Whether some may go at `now`.
    fn turn(&mut self, now: u64) -> bool {
        if now < self.paused || (self.last != 0 && now < self.last + WINDOWS_TURN_MS) {
            return false;
        }
        self.last = now;
        self.gone.retain(|_, at| now < *at + 300_000);
        true
    }

    /// The window of `key` is made at `now`: whether it had been let go so.
    fn made(&mut self, key: (u64, u64), now: u64) -> bool {
        if self.gone.remove(&key).is_none() {
            return false;
        }
        self.again.push_back(now);
        while self.again.front().is_some_and(|&at| at + 10_000 < now) {
            self.again.pop_front();
        }
        if self.again.len() > RETAKEN_MOST {
            self.paused = now + 60_000;
            self.again.clear();
        }
        true
    }
}

static RULED: std::sync::LazyLock<Mutex<Ruled>> = std::sync::LazyLock::new(Default::default);

/// Since the start: windows let go by [`window_idle_s`]; of them asked for
/// again, the microseconds their making took on the asking threads, the
/// longest.
pub(crate) static RULED_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The idle time of windows (ms) with `bytes` of them, by free memory
/// `by_ram` and [`window_idle_s`] `set`.
fn window_idle_ms(by_ram: u64, bytes: u64, set: u64) -> u64 {
    if set == 0 || bytes <= windows_many() { by_ram } else { by_ram.min(set.saturating_mul(1000)) }
}

/// Windows unused for `ms` and their bytes; of them those no list and no
/// slot holds, and their bytes.
pub(crate) fn windows_idle(ms: u64) -> [u64; 4] {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    let mut out = [0u64; 4];
    for (key, s) in loose.iter().filter(|(key, s)| own_key(key, s)) {
        if crate::host::long_ago(s.used.load(Ordering::Relaxed), ms, 4) {
            out[0] += 1;
            out[1] += s.len;
            if held_by_map_alone(&loose, key, s) {
                out[2] += 1;
                out[3] += s.len;
            }
        }
    }
    out
}

/// A window outside buffers as `crate::unmapped`'s census sees it: its own
/// key, when it was last asked for ([`crate::host::moment`]), whether it is
/// title memory in place, whether nothing but the table of windows holds it
/// ([`held_by_map_alone`]).
pub(crate) struct WindowLook {
    pub(crate) start: u64,
    pub(crate) len: u64,
    pub(crate) used: u64,
    pub(crate) placed: bool,
    pub(crate) alone: bool,
}

/// Every window outside buffers, by its own key, in address order. No copy
/// is kept: one held by the census would be held for the sweeps.
pub(crate) fn windows_looked() -> Vec<WindowLook> {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    loose
        .iter()
        .filter(|(key, s)| own_key(key, s))
        .map(|(key, s)| WindowLook {
            start: s.start,
            len: s.len,
            used: s.used.load(Ordering::Relaxed),
            placed: s.place.is_some(),
            alone: held_by_map_alone(&loose, key, s),
        })
        .collect()
}

/// `crate::unmapped` (`VICTORY_WINDOWS_UNMAPPED_GO=1`): the windows outside
/// buffers, by their own keys and not in place, that overlap one of `ranges`
/// (in order, apart), each with the address of its copy (not the copy: one
/// held there would be held for the sweeps); in key order.
pub(crate) fn windows_over(ranges: &[(u64, u64)]) -> Vec<((u64, u64), usize)> {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    let reach = LONGEST_WINDOW.load(Ordering::Relaxed).max(WINDOW);
    let mut out = Vec::new();
    for &(at, end) in ranges {
        for (key, s) in loose.range((at.saturating_sub(reach), 0)..(end, 0)) {
            if own_key(key, s) && s.place.is_none() && key.0 + key.1 > at {
                out.push((*key, Arc::as_ptr(s) as usize));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// What became of a window [`let_go_unmapped`] was asked to let go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Going {
    /// Let go: its bytes.
    Gone(u64),
    /// A list, a flight, a pass or a thread holds the copy.
    HeldByCopy,
    /// A descriptor slot or a thread's cache of made views keeps its host
    /// buffer.
    HeldBySlot,
    /// Not in the table under that key, or another copy is.
    Absent,
}

/// `crate::unmapped` (`VICTORY_WINDOWS_UNMAPPED_GO=1`): lets go of each of
/// `windows` (own key, the address of the copy looked at) that nothing but
/// the table of windows holds, as [`let_go_idle`] lets go of one idle long
/// enough, by the same test and in the same way: taken out of the table
/// under all its keys with the table held from the look to the removal (no
/// thread is handed it in between), the threads' remembered answers made
/// stale, and its buffer dropped once every submission running now has
/// finished. Its memory asked for again makes a window anew. One per window,
/// in order.
pub(crate) fn let_go_unmapped(windows: &[((u64, u64), usize)]) -> Vec<Going> {
    let look = |map: &BTreeMap<(u64, u64), Arc<Shadow>>, key: &(u64, u64), id: usize| match map.get(key) {
        Some(s) if Arc::as_ptr(s) as usize == id && own_key(key, s) => {
            let keys = if window_reuse() { keys_of(map, s).len() } else { 1 };
            if Arc::strong_count(s) != keys {
                Going::HeldByCopy
            } else if crate::host::references(&s.buffer) != 1 {
                Going::HeldBySlot
            } else {
                Going::Gone(s.len)
            }
        }
        _ => Going::Absent,
    };
    // First under the shared lock: in the usual case every one is held, and
    // the table is not taken from the translating threads.
    {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        let answers: Vec<Going> = windows.iter().map(|(key, id)| look(&*map, key, *id)).collect();
        if !answers.iter().any(|a| matches!(a, Going::Gone(_))) {
            return answers;
        }
    }
    let mut gone: Vec<Arc<Shadow>> = Vec::new();
    let answers = {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let answers: Vec<Going> = windows.iter().map(|(key, id)| look(&*map, key, *id)).collect();
        if answers.iter().any(|a| matches!(a, Going::Gone(_))) {
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
            LOOSE_GONE.fetch_add(1, Ordering::SeqCst);
        }
        for ((key, _), answer) in windows.iter().zip(&answers) {
            if !matches!(answer, Going::Gone(_)) {
                continue;
            }
            let keys = match map.get(key) {
                Some(shadow) if window_reuse() => keys_of(&map, shadow),
                Some(_) => vec![*key],
                None => continue,
            };
            let mut removed = None;
            for k in keys {
                if let Some(s) = map.remove(&k) {
                    removed.get_or_insert(s);
                }
            }
            gone.extend(removed);
        }
        answers
    };
    if !gone.is_empty() {
        let (went, bytes) = (gone.len(), gone.iter().map(|s| s.len).sum::<u64>());
        crate::host::trail(|| {
            format!("unmapped: {went} host copies of windows over title memory no longer mapped let go ({} KiB), held by no list and no slot", bytes >> 10)
        });
    }
    for shadow in gone {
        LET_GO[0].fetch_add(1, Ordering::Relaxed);
        LET_GO[1].fetch_add(shadow.len, Ordering::Relaxed);
        crate::host::retire(shadow);
    }
    answers
}

/// Optional byte cap for loose title-window copies, in MiB. Unset or `0`
/// keeps today's sweep. A positive value caps the copies only in the Watch
/// and High RAM bands; Calm is unchanged.
fn window_budget() -> Option<u64> {
    static MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_WINDOW_BUDGET_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .map(|v| v.saturating_mul(1 << 20))
    })
}

/// Oldest eligible copies to remove until their unique bytes fit `keep`.
/// Entries are `(last-used moment, bytes, unique copy identity)`, already
/// sorted oldest first; one copy standing under several keys counts once.
fn window_victims(entries: &[(u64, u64, usize)], keep: u64) -> Vec<usize> {
    let mut left = 0u64;
    let mut seen = std::collections::HashSet::new();
    for &(_, bytes, id) in entries {
        if seen.insert(id) {
            left = left.saturating_add(bytes);
        }
    }
    let mut out = Vec::new();
    for (i, &(_, bytes, id)) in entries.iter().enumerate() {
        if left <= keep {
            break;
        }
        if seen.remove(&id) {
            left = left.saturating_sub(bytes);
            out.push(i);
        }
    }
    out
}

/// Kept between sweeps so one sample near a watermark does not toggle the
/// policy on the next submission.
static WINDOW_BAND: std::sync::Mutex<crate::host::RamBand> =
    std::sync::Mutex::new(crate::host::RamBand::Calm);

/// Lets go of the copies of windows outside buffers that nothing names any
/// more. They were never freed, and the world's streaming keeps asking for
/// new ones: 648 windows (2.8 GB) when the cutscene began, 974 (4.3 GB)
/// eight minutes later (run 24). A window goes when
/// - only the table of windows holds its copy: no list not yet reset reads
///   or writes it, no pass over the heap keeps its range, no submission is
///   comparing it;
/// - only the copy holds its host buffer: no descriptor slot views it (a
///   slot keeps the buffer it views, `HostHeap::kept`), so no draw can read
///   it through a slot made earlier;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// The next read of that memory makes a new copy and copies the window
/// again. Called before a submission starts, by the thread that submits.
pub(crate) fn let_go_idle() {
    const IDLE_FRAMES: u64 = 4;
    let budget = window_budget();
    let mut idle_ms = crate::host::ram_idle_ms(crate::host::available_ram());
    // Under 4 GiB left (free memory or commit): what the translating threads'
    // caches of made views keep goes too, every 2 s at most, so the windows
    // only those caches hold can go at the next sweeps.
    if idle_ms < 10_000 {
        static ANEW: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let last = ANEW.load(Ordering::Relaxed);
        if now >= last + 2_000 && ANEW.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            crate::descriptor::host::mirror_caches_anew();
            let_go_held_everywhere();
            LET_GO[2].fetch_add(1, Ordering::Relaxed);
        }
    }
    let mut keep = u64::MAX;
    if let Some(bytes) = budget
        && let Some((working, private, free, commit, total, limit)) = crate::host::ram_sample()
    {
        let mut band = WINDOW_BAND.lock().unwrap_or_else(|e| e.into_inner());
        *band = crate::host::ram_band(*band, working, private, free, commit, total, limit);
        match *band {
            crate::host::RamBand::Calm => {}
            crate::host::RamBand::Watch => {
                idle_ms = idle_ms.min(10_000);
                keep = bytes;
            }
            crate::host::RamBand::High => {
                idle_ms = idle_ms.min(2_000);
                keep = bytes / 2;
            }
        }
    }
    let by_ram = idle_ms;
    let mut idle_ms = {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        let bytes = map.iter().filter(|(key, s)| own_key(key, s)).map(|(_, s)| s.len).sum();
        window_idle_ms(idle_ms, bytes, window_idle_s())
    };
    // (Free memory that asks for more than that goes unbounded, as before.)
    let ruled = idle_ms < by_ram && keep == u64::MAX;
    if ruled && !RULED.lock().unwrap_or_else(|e| e.into_inner()).turn(crate::host::now_ms()) {
        idle_ms = by_ram;
    }
    let ruled = ruled && idle_ms < by_ram;
    // First check under a shared read lock whether any window is even
    // eligible to be let go; in steady state none is, so avoiding
    // `LOOSE.write()` prevents stalling concurrent list translation threads.
    // (A window stands under its own key and its aliases, `window_reuse`:
    // looked at under its own, held by the map alone when only its keys
    // hold it, and taken out under all of them.)
    let idle = |map: &BTreeMap<(u64, u64), Arc<Shadow>>, key: &(u64, u64), s: &Arc<Shadow>| {
        crate::host::long_ago(s.used.load(Ordering::Relaxed), idle_ms, IDLE_FRAMES) && held_by_map_alone(map, key, s)
    };
    {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        if !map.iter().any(|(key, s)| idle(&map, key, s)) {
            return;
        }
    }
    let gone: Vec<Arc<Shadow>> = {
        // Held from the look to the removal: `loose` hands a copy out
        // under the same lock, so none is handed out in between.
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            return;
        }
        let mut eligible: Vec<(u64, (u64, u64), usize, u64)> = map
            .iter()
            .filter(|(key, s)| idle(&map, key, s))
            .map(|(&key, s)| {
                (s.used.load(Ordering::Relaxed), key, Arc::as_ptr(s) as usize, s.len)
            })
            .collect();
        eligible.sort_unstable_by_key(|&(used, _, _, _)| used);
        if ruled {
            eligible.truncate(WINDOWS_A_TURN);
        }
        let victims = if keep == u64::MAX {
            (0..eligible.len()).collect()
        } else {
            let entries: Vec<(u64, u64, usize)> = eligible
                .iter()
                .map(|&(used, _, id, len)| (used, len, id))
                .collect();
            window_victims(&entries, keep)
        };
        if !victims.is_empty() {
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
            LOOSE_GONE.fetch_add(1, Ordering::SeqCst);
        }
        let mut gone = Vec::with_capacity(victims.len());
        for i in victims {
            let key = eligible[i].1;
            let keys = match map.get(&key) {
                Some(shadow) if window_reuse() => keys_of(&map, shadow),
                Some(_) => vec![key],
                None => continue,
            };
            let mut removed = None;
            for k in keys {
                if let Some(s) = map.remove(&k) {
                    removed.get_or_insert(s);
                }
            }
            gone.extend(removed);
        }
        gone
    };
    if !gone.is_empty() {
        let (went, bytes) = (gone.len(), gone.iter().map(|s| s.len).sum::<u64>());
        crate::host::trail(|| {
            format!("sweep: {went} host copies of windows of title memory let go ({} KiB), held by no list and no slot", bytes >> 10)
        });
    }
    if ruled && !gone.is_empty() {
        let now = crate::host::now_ms();
        RULED_COUNTS[0].fetch_add(gone.len() as u64, Ordering::Relaxed);
        RULED.lock().unwrap_or_else(|e| e.into_inner()).gone.extend(gone.iter().map(|s| ((s.start, s.len), now)));
    }
    for shadow in gone {
        LET_GO[0].fetch_add(1, Ordering::Relaxed);
        LET_GO[1].fetch_add(shadow.len, Ordering::Relaxed);
        // Nothing runs now and nothing names it: freed at once unless a
        // submission is running after all.
        crate::host::retire(shadow);
    }
}

/// For the memory line: host copies alive and their bytes, of them the
/// windows of memory outside buffers and their bytes, and the snapshot
/// buffers kept for reuse and the bytes they reserve.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 6] {
    let (windows, window_bytes) = {
        let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        // Each copy once: a window may stand under several keys.
        let mut seen = std::collections::HashSet::new();
        let bytes: u64 = loose
            .values()
            .filter(|s| seen.insert(Arc::as_ptr(s) as usize))
            .map(|s| s.len)
            .sum();
        (seen.len() as u64, bytes)
    };
    let (kept, kept_bytes) = {
        let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        (pool.len() as u64, pool.iter().map(|v| v.capacity() as u64).sum::<u64>())
    };
    [
        LIVE[0].load(Ordering::Relaxed),
        LIVE[1].load(Ordering::Relaxed),
        windows,
        window_bytes,
        kept,
        kept_bytes,
    ]
}

// SAFETY: D3D12 resources are free-threaded; `data` is a persistent mapping
// written only on the submitting thread.
unsafe impl Send for Shadow {}
// SAFETY: as above.
unsafe impl Sync for Shadow {}

impl Shadow {
    /// The host GPU address of a title address inside the buffer.
    pub(crate) fn gpu(&self, address: u64) -> u64 {
        self.gpu + (address - self.start)
    }

    /// The title memory the copy is of: its start and length.
    pub(crate) fn span(&self) -> (u64, u64) {
        (self.start, self.len)
    }

    /// The offset of a title address in the copy, if it lies in it.
    pub(crate) fn offset_in(&self, address: u64) -> Option<u64> {
        address.checked_sub(self.start).filter(|&at| at < self.len)
    }

    /// Bytes from a title address to the buffer's end.
    pub(crate) fn left(&self, address: u64) -> u64 {
        (self.start + self.len).saturating_sub(address)
    }

    /// Whether the memory behind the copy turned out not to be write-watched:
    /// every refresh then copies its whole range.
    pub(crate) fn unwatched(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == NOT_WATCHED
    }

    /// Whether the kernel's write watch was found to cover the copy's memory
    /// (not the guards of `crate::watch`), and it is title memory a CPU side
    /// of ours copies: where `crate::landreads` may set its read guards.
    pub(crate) fn kernel_watched(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == 1 && self.place.is_none() && !self.gpu_only && !self.own_sided()
    }

    /// Whether a submission asks the kernel about the copy's ranges ahead:
    /// not of memory that is not watched, nor of view memory, which the
    /// kernel would refuse (and with it the ranges asked about together).
    pub(crate) fn asked_ahead(&self) -> bool {
        // (An arena that is its own CPU side asks the write watch nothing.)
        let watched = self.watched.load(Ordering::Relaxed);
        watched != NOT_WATCHED && (watched != GUARDED || !crate::watch::light()) && !self.own_sided()
    }

    /// The copy's own number (see the field).
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether it is no copy but title memory in place (`crate::inplace`).
    pub(crate) fn in_place(&self) -> bool {
        self.place.is_some()
    }

    /// For the log (`VICTORY_COPY_WAIT_TRACE`): what kind of copy it is.
    pub(crate) fn kind_name(&self) -> &'static str {
        match (&self.place, self.gpu_only, self.window, &self.card) {
            (Some(_), ..) => "title memory in place",
            (_, true, ..) => "memory only the card uses",
            (_, _, true, Some(card)) if card.own.is_some() || card.offset > 0 => "by address, an arena",
            (_, _, true, Some(_)) => "by address, two sides",
            (_, _, true, None) if self.mapped => "a window outside buffers, mapped",
            (_, _, true, None) => "a window outside buffers",
            (_, _, false, Some(_)) => "a title buffer's copy, on the card",
            (_, _, false, None) => "a title buffer's copy",
        }
    }

    /// Whether its shaders' side is in the card's memory ([`cards`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn on_card(&self) -> bool {
        self.card.is_some()
    }

    /// Whether it is a window of title memory outside buffers, not a title
    /// buffer's copy (`crate::memory`'s dump; `VICTORY_COPY_WAIT_TRACE`).
    pub(crate) fn is_window(&self) -> bool {
        self.window
    }

    /// Diagnostics (`crate::memory`'s dump): the copy's bytes as its CPU side
    /// holds them now, and what that side is: `shared` (a copy in the PC's
    /// memory, which shaders read and the card writes in place: its bytes
    /// as the card has them, writes of submissions still running aside),
    /// `cpu` (a copy in the card's memory: its CPU side, which may be older
    /// than the card's), `title` (title memory itself, in place). None when
    /// longer than `most` or there is no CPU side.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn side_bytes(&self, most: u64) -> Option<(Vec<u8>, &'static str)> {
        if self.len > most || self.data.is_null() {
            return None;
        }
        let kind = if self.place.is_some() {
            if !crate::texture::committed(self.data.cast_const(), self.len as usize) {
                return None;
            }
            "title"
        } else if self.card.is_some() {
            "cpu"
        } else {
            "shared"
        };
        // SAFETY: the mapping holds the copy's `len` bytes; the card may be
        // writing them, and each byte read is one it held at some moment.
        let bytes = unsafe { std::slice::from_raw_parts(self.data.cast_const(), self.len as usize) }.to_vec();
        Some((bytes, kind))
    }

    /// Whether shaders were ever declared to write it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn shader_written(&self) -> bool {
        self.written.load(Ordering::Relaxed)
    }

    /// Offset of a title address from the buffer's start.
    pub(crate) fn offset(&self, address: u64) -> u64 {
        address - self.start + self.place.as_ref().map_or(0, |place| place.1)
    }

    /// Title memory `[start, start + len)` in place: `placed` is a buffer
    /// over it in a heap opened on it. Shaped as a copy so that everything
    /// that binds, views or keeps a copy works on it unchanged; what
    /// copies does nothing ([`Shadow::update`], [`Shadow::gpu_writes`]).
    fn placed(placed: crate::inplace::Placed, start: u64, len: u64, window: bool, tells: bool) -> Shadow {
        crate::host::name(&placed.buffer, || format!("title memory {start:#x}+{len:#x} in place"));
        let mut shadow = Shadow::new(placed.buffer, start as *mut u8, placed.gpu, start, len);
        // Not a copy: not counted with them, and nothing asks what the
        // title wrote there.
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(len, Ordering::Relaxed);
        *shadow.watched.get_mut() = NOT_WATCHED;
        shadow.window = window;
        shadow.place = Some((placed.heap, placed.bias));
        shadow.place_tells = tells;
        shadow
    }

    /// Whether it is title memory in place whose shader writes are declared
    /// (its `place_tells`).
    pub(crate) fn in_place_tells(&self) -> bool {
        self.place.is_some() && self.place_tells
    }

    /// Brings `len` bytes at `address` up to date when `list` is submitted,
    /// and keeps the copy alive until the list is reset.
    pub(crate) fn refresh(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        // (What asked for it, noted for `VICTORY_COPY_WAIT_TRACE`.)
        let asked = if crate::host::copy_wait::on() { crate::host::copy_wait::asked() } else { Default::default() };
        let len = len.min(self.start + self.len - address);
        // Memory only the GPU uses (`crate::watch::gpu_only`): the title has
        // nothing to bring up; only kept alive with the list, as the step
        // would have kept it.
        if self.gpu_only || crate::watch::gpu_only(address as usize, (address + len) as usize) {
            if list.first_use(1 << 62 | Arc::as_ptr(self) as usize) {
                list.keep(&self.buffer);
            }
            return;
        }
        list.defer_refresh(self, address as usize, len as usize, asked);
    }

    /// Whether the copy is of title memory only the GPU uses
    /// (`crate::watch::gpu_only`, as it was when the copy was made).
    pub(crate) fn gpu_only(&self) -> bool {
        self.gpu_only
    }

    /// The bytes of the host buffer.
    pub(crate) fn width(&self) -> u64 {
        // SAFETY: a live buffer.
        *self.width.get_or_init(|| unsafe { self.buffer.GetDesc() }.Width)
    }

    fn new(buffer: ID3D12Resource, data: *mut u8, gpu: u64, start: u64, len: u64) -> Shadow {
        let pages = (start + len).div_ceil(PAGE as u64) - start / PAGE as u64;
        LIVE[0].fetch_add(1, Ordering::Relaxed);
        LIVE[1].fetch_add(len, Ordering::Relaxed);
        Shadow {
            landings: Mutex::default(),
            landing: Default::default(),
            landed_dw: Mutex::default(),
            width: Default::default(),
            buffer,
            data,
            gpu,
            start,
            len,
            copied: Mutex::new(vec![0; pages as usize]),
            ranged: Mutex::new([(0, 0, 0); TAKEN_VIEWS_MOST]),
            ranged_seq: AtomicU64::new(0),
            ranged_slots: std::array::from_fn(|_| (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0))),
            part_taken: Mutex::default(),
            watched: AtomicU8::new(0),
            pending: Mutex::default(),
            pending_any: Default::default(),
            flights: Mutex::default(),
            before: Mutex::default(),
            merging: RwLock::default(),
            kept: Mutex::default(),
            used: AtomicU64::new(crate::host::moment()),
            asked: [AtomicU64::new(u64::MAX), AtomicU64::new(0)],
            unsized_asks: AtomicU64::new(0),
            reach: AtomicU64::new(0),
            reach_frame: AtomicU64::new(0),
            written: Default::default(),
            id: {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            card: None,
            window: false,
            changes_only: Default::default(),
            mapped: false,
            place: None,
            place_tells: false,
            gpu_only: crate::watch::gpu_only(start as usize, (start + len) as usize),
            early_state: std::sync::atomic::AtomicI32::new(0),
            wc: AtomicU8::new(0),
            ahead: AtomicU8::new(AHEAD_IDLE),
            ahead_bytes: AtomicU64::new(0),
            ahead_streamed: Default::default(),
            users: Default::default(),
            pool: PoolKind::None,
            card_owns: Default::default(),
            card_listed: Default::default(),
            title_seen: AtomicU64::new(crate::frame::current()),
            echo_now: AtomicU8::new(ECHO_COMPARE),
            echo_quiet_n: Default::default(),
            echo_owed: Mutex::new(Vec::new()),
            walk_said: Mutex::new(Vec::new()),
        }
    }

    /// Non-blocking attempt by an R2 early-prep worker to acquire exclusive
    /// early-copy ownership (`early_state: 0 -> -1`). Returns `None` if any
    /// flight or lane submission holds this copy, if shader writes are pending,
    /// if another early-prep worker is copying it, or if the copy needs no
    /// CPU refresh (`in_place` / `gpu_only`).
    pub(crate) fn try_early_lock(self: &Arc<Self>) -> Option<EarlyLock> {
        self.try_early_lock_why().ok()
    }

    /// [`Shadow::try_early_lock`], and why not if not.
    pub(crate) fn try_early_lock_why(self: &Arc<Self>) -> Result<EarlyLock, EarlyHeld> {
        if self.place.is_some() || self.gpu_only {
            return Err(EarlyHeld::NoCopy);
        }
        if self.writes_pending() {
            return Err(EarlyHeld::WritesPending);
        }
        match self.early_state.compare_exchange(0, -1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(EarlyLock(self.clone())),
            Err(state) if state < 0 => Err(EarlyHeld::Busy),
            Err(_) => Err(EarlyHeld::Held),
        }
    }

    /// Whether a submission's hold on it may end with the submission's
    /// preparing rather than with its landing (`VICTORY_PREP_WINDOWS=1`,
    /// `crate::host::prep`): a window of title memory outside buffers that
    /// the card reads where the CPU writes it (in the PC's memory, or in the
    /// card's memory the CPU maps), with no side in the card's own memory,
    /// no range whose shaders' writes the card keeps (`crate::cardowns`,
    /// `crate::cardall`) and no shaders' writes pending. Such a window is
    /// refreshed by the lane today while flights that read it are in the air
    /// (every submission's refresh takes the title's newer bytes into it;
    /// single-sided, [`windows_own`]); nothing reads it when a flight lands.
    pub(crate) fn plain_window(&self) -> bool {
        self.window
            && self.card.is_none()
            && self.place.is_none()
            && !self.gpu_only
            && !self.card_owns.load(Ordering::Relaxed)
            && !self.writes_pending()
    }

    /// With `VICTORY_SUBMIT_PREP_CHECK=1` (`crate::host::prep`): of the
    /// copy's `[from, to)` (title addresses), how many 64 KiB pages hold bytes
    /// other than title memory's now; `None` where it is not compared (a copy
    /// in card memory the CPU maps, slow to read; title memory in place; no
    /// copy of its own; shaders' writes pending, which the copy holds first).
    pub(crate) fn differs_from_title(&self, from: usize, to: usize) -> Option<u64> {
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        if self.mapped || self.place.is_some() || self.gpu_only || self.card.is_some() || self.writes_pending() || self.data.is_null() {
            return None;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        let mut differing = 0;
        let mut at = from;
        // (Read as a refresh reads: a guarded page this touches is the echo's,
        // `crate::landreads`.)
        let _mark = (from < to).then(|| crate::landreads::mark(crate::landreads::Who::Refresh));
        while at < to {
            let next = ((at / PAGE + 1) * PAGE).min(to);
            let differs = TITLE.with_borrow_mut(|title| {
                title.resize(PAGE, 0);
                let title = &mut title[..next - at];
                crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, next - at, false);
                // SAFETY: inside the copy's mapping (`[from, to)` is cut to
                // the buffer).
                let held = unsafe { std::slice::from_raw_parts(self.data.add(at - start).cast_const(), next - at) };
                held != &*title
            });
            differing += u64::from(differs);
            at = next;
        }
        Some(differing)
    }

    /// Acquires an active-flight / lane hold (`early_state >= 0 -> +1`). If an
    /// R2 early-prep worker is currently mid-copy (`-1`), waits for it to
    /// finish (at which point the copy is already up to date).
    pub(crate) fn acquire_flight(self: &Arc<Self>) -> FlightGuard {
        loop {
            let state = self.early_state.load(Ordering::Acquire);
            if state >= 0 {
                if self
                    .early_state
                    .compare_exchange_weak(state, state + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return FlightGuard(self.clone());
                }
                continue;
            }
            EARLY_WAITERS.fetch_add(1, Ordering::SeqCst);
            let mut g = EARLY_WAIT.0.lock().unwrap_or_else(|e| e.into_inner());
            while self.early_state.load(Ordering::SeqCst) < 0 {
                g = EARLY_WAIT.1.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            drop(g);
            EARLY_WAITERS.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Non-blocking [`Shadow::acquire_flight`], returning `None` if an R2
    /// early-prep worker currently holds exclusive early-copy access.
    pub(crate) fn try_acquire_flight_now(self: &Arc<Self>) -> Option<FlightGuard> {
        loop {
            let state = self.early_state.load(Ordering::Acquire);
            if state < 0 {
                return None;
            }
            if self
                .early_state
                .compare_exchange_weak(state, state + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(FlightGuard(self.clone()));
            }
        }
    }

    /// `[address, address + len)` cut to the buffer, as offsets in the copy.
    fn inside(&self, address: usize, len: usize) -> (usize, usize) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let from = address.clamp(start, end);
        (from - start, (address + len).clamp(from, end) - start)
    }

    /// Shaders of `list` may write `[address, address + len)` of the copy
    /// (unordered access): after the list's submission has run, the range
    /// is copied back into title memory, where the title reads it; until
    /// then no refresh copies title memory over it. Call after the
    /// [`Shadow::refresh`] that gives the shaders the title's data.
    ///
    /// shortcut: what shaders wrote is found by keeping the range's bytes
    /// before the submission (a copy per declared range and submission);
    /// a GPU-side dirty mask would save that if big ranges make it slow.
    pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        // In place the shaders write title memory itself: no snapshot, no
        // compare, nothing to copy back, and no wait on its account.
        // shortcut (renderer port 1, and `VICTORY_INPLACE_TELL=0`): another
        // host copy of the same bytes (a title buffer inside this one with a
        // copy of its own, a texture in it) is not told: the card's writes
        // are not seen by write watching. Only the
        // GPU's memory (`gpu_only`): nothing of it goes back either.
        // With `crate::inplace::tells` the range is declared all the same:
        // flights hold readers of it off, and it is noted written at landing
        // ([`in_place_written`]); nothing is snapshotted or compared.
        if self.gpu_only || (self.place.is_some() && !self.place_tells) {
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        let len = len.min(self.left(address));
        if self.wc_left(len) {
            return;
        }
        // `crate::cardowns` and `crate::cardall` (off by default): the listed
        // title ranges, and the ranges the general rule leaves to the card,
        // stay on the card; the rest of the range is declared as ever.
        // (`crate::cardclass` with `VICTORY_CARD_CLASS=1` drives the general
        // rule: only the title's card-owned buffers are left on the card.)
        if self.card.is_some() && (crate::cardowns::on() || crate::cardall::on()) {
            // (Declared in this list before: what of it was to be declared
            // is, and declaring it again adds nothing.)
            let first = list.card_owned_new(self, address as usize, len as usize);
            if !first && crate::host::declare_once() {
                return;
            }
            let listed = crate::cardowns::cut_declared(address, len);
            let by_list = listed.is_some();
            let (mut kept, listed_left) = listed.unwrap_or_else(|| (vec![(address, len)], 0));
            let mut all_left = 0;
            if crate::cardall::on() {
                let mut rest = Vec::with_capacity(kept.len());
                for (at, n) in kept {
                    match crate::cardall::cut_declared(self, at, n) {
                        Some((more, left)) => {
                            rest.extend(more);
                            all_left += left;
                        }
                        None => rest.push((at, n)),
                    }
                }
                kept = rest;
            }
            if by_list {
                self.card_owns_now();
            }
            if all_left > 0 {
                self.card_owns_parts();
            }
            if first {
                if by_list {
                    crate::cardowns::left(listed_left);
                }
                if all_left > 0 {
                    crate::cardall::left(all_left);
                }
            }
            for (at, n) in kept {
                list.defer_gpu_write(self, at as usize, n as usize);
            }
            return;
        }
        list.defer_gpu_write(self, address as usize, len as usize);
    }

    /// Shaders' writes to a range of `crate::cardowns`'s list are left on
    /// the card in this copy: from the first time on, only the dwords the
    /// title changes go up ([`Shadow::keep_stores`]), and no page whole.
    pub(crate) fn card_owns_now(self: &Arc<Self>) {
        self.card_keeps_writes();
        if !self.card_listed.swap(true, Ordering::Relaxed) {
            crate::cardowns::copy_seen(self);
        }
    }

    /// Shaders' writes to some of its title memory are left on the card
    /// (`crate::cardowns`): as [`Shadow::card_owns_now`], without telling
    /// `crate::cardowns`. Every refresh of the copy takes only the dwords
    /// the title changed.
    pub(crate) fn card_keeps_writes(&self) {
        if !self.changes_only.load(Ordering::Relaxed) {
            self.keep_stores();
        }
        if !self.card_owns.load(Ordering::Relaxed) {
            self.card_owns.store(true, Ordering::Relaxed);
        }
    }

    /// Shaders' writes to parts of its title memory are left on the card by
    /// the general rule (`crate::cardall`): refreshes take those parts by the
    /// dwords the title changed ([`crate::cardall::kept_parts`]), the rest as
    /// before.
    pub(crate) fn card_owns_parts(&self) {
        if !self.card_owns.load(Ordering::Relaxed) {
            self.card_owns.store(true, Ordering::Relaxed);
        }
    }

    /// Whether what shaders write in this copy stays on the card
    /// ([`wc_no_back`]): a copy in the card's memory, at least
    /// [`wc_no_back_min`] long, all of it in write-combined title memory.
    /// Counted with its `len` bytes if so. The first time it is, only the
    /// dwords the title changes go up from then on ([`Shadow::keep_stores`]):
    /// the CPU's side no longer has what shaders wrote, and a page sent up
    /// whole would go over it.
    fn wc_left(&self, len: u64) -> bool {
        if self.card.is_none() || self.len < wc_no_back_min() || !wc_no_back() {
            return false;
        }
        let whole = match self.wc.load(Ordering::Relaxed) {
            0 => {
                let whole = crate::watch::write_combined(self.start as usize, (self.start + self.len) as usize);
                if whole {
                    self.keep_stores();
                }
                self.wc.store(if whole { 2 } else { 1 }, Ordering::Release);
                whole
            }
            known => known == 2,
        };
        if whole {
            WC_LEFT[0].fetch_add(1, Ordering::Relaxed);
            WC_LEFT[1].fetch_add(len, Ordering::Relaxed);
        }
        whole
    }

    /// At submission, after the range's refresh: a submitted list's shaders
    /// write this range. Its bytes are kept to tell later what the GPU wrote:
    /// one snapshot per copy and submission, each byte taken once, when the
    /// first range holding it is declared (the world declares overlapping
    /// views of its 174 MB heap dozens of times, from different offsets: a
    /// snapshot grown to cover each was copied whole every time), in reused
    /// memory (fresh snapshots cost ~2.3 million page faults per world
    /// frame).
    pub(crate) fn writing(&self, address: usize, len: usize) {
        if self.place.is_some() || self.gpu_only {
            return;
        }
        // (A window whose first use declares a write and refreshes nothing:
        // its first copy ahead is in before the snapshot is taken.)
        let _users = self.enter();
        let range = (address, address + len);
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // With the copy-back on its own thread: counted for this submission
        // (once), whether or not an earlier one still holds the range.
        if relay() {
            self.flights.lock().unwrap_or_else(|e| e.into_inner()).declare(range, PREPARED.load(Ordering::Relaxed));
        }
        // Dispatches declare the same ranges thousands of times.
        if pending.contains(&range) {
            return;
        }
        // In the card's memory: no snapshot. What shaders wrote is found on
        // the card (`Host::card_before` reads the declared ranges from the
        // lists).
        if self.card.is_some() {
            pending.push(range);
            self.pending_any.store(true, Ordering::Release);
            return;
        }
        // The parts no declared range holds yet: their bytes are taken now,
        // just after the range's refresh (a part declared earlier has not
        // been refreshed since, and keeps the bytes taken then).
        let parts = snapshot_parts(self.inside(address, len), &pending, |(a, e)| self.inside(a, e - a));
        pending.push(range);
        self.pending_any.store(true, Ordering::Release);
        let taken: usize = parts.iter().map(|&(from, to)| to.saturating_sub(from)).sum();
        BACK_CLASS[usize::from(!self.window)].fetch_add(taken as u64, Ordering::Relaxed);
        let total = self.len as usize;
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = before.get_or_insert_with(|| pooled(total));
        if keeps() {
            // Piece by piece, and only the pieces not known current. A
            // piece the part holds whole is current from now on; of a
            // piece it holds partly only the part's bytes are taken, as
            // without the switch, and it is taken again next time (the
            // rest of it may belong to a range declared earlier, whose
            // bytes stay as they were taken).
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if kept.0.is_empty() {
                kept.0 = vec![false; self.pieces(0, total.max(1)).end];
            }
            for (from, to) in parts {
                if from >= to {
                    continue;
                }
                for piece in self.pieces(from, to) {
                    if kept.0[piece] {
                        continue;
                    }
                    let (lo, hi) = self.piece(piece);
                    let whole = from <= lo && hi <= to;
                    let (lo, hi) = (lo.max(from), hi.min(to));
                    // SAFETY: as below; `hi <= total`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(self.data.add(lo), snapshot.as_mut_ptr().add(lo), hi - lo);
                    }
                    kept.0[piece] = whole;
                }
            }
            return;
        }
        if wide_back() {
            // Noted, and taken with the submission's other snapshots when
            // its refreshes are done (`take_snapshots`): the range is
            // declared from here on, so nothing changes its bytes before
            // then. The snapshot's memory stays where it is until the
            // range is done with (`copy_back_done`).
            let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            let (data, snapshot) = (self.data as usize, snapshot.as_mut_ptr() as usize);
            snaps.extend(parts.into_iter().filter(|&(from, to)| from < to).map(|(from, to)| (data + from, snapshot + from, to - from)));
            return;
        }
        for (from, to) in parts {
            if from < to {
                // SAFETY: the copy's mapping and the snapshot's allocation
                // (`pooled`) both hold `total` bytes, and `to <= total`.
                unsafe {
                    copy_wide(self.data.add(from), snapshot.as_mut_ptr().add(from), to - from);
                }
            }
        }
    }

    /// After the submission ran: copies the bytes its shaders wrote back
    /// into title memory (unmapped pages left alone), and only those: the
    /// title's threads write the same buffers while the GPU runs (its
    /// command memory shares the big GPU heap with what shaders write), and
    /// putting back the copy's older bytes there broke the title's own
    /// records (a fence list read as -1, title+0x4e9b54a). Returns the bytes
    /// written. The range must lie in ranges declared with
    /// [`Shadow::writing`] and not yet done: `Host::execute` passes the
    /// union of a submission's ranges, each byte once, then calls
    /// [`Shadow::copy_back_done`].
    pub(crate) fn copy_back(&self, address: usize, len: usize) -> usize {
        self.copy_back_with(address, len, None)
    }

    /// [`Shadow::copy_back`]; `found`, if given, is the pieces of the range
    /// that differ from the snapshot, found beforehand ([`find_all`]).
    pub(crate) fn copy_back_with(&self, address: usize, len: usize, found: Option<Vec<(usize, usize)>>) -> usize {
        if self.place.is_some() || self.gpu_only {
            return 0;
        }
        let _mark = crate::landreads::mark(crate::landreads::Who::Landing);
        let snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = 0;
        let (from, to) = self.inside(address, len);
        let start = self.start as usize;
        self.compared(from, to);
        if let Some(before) = &*snapshot
            && from < to
        {
            // SAFETY: `writing` set the snapshot's bytes of every declared
            // range, at the copy's offsets.
            let before = unsafe { std::slice::from_raw_parts(before.as_ptr().add(from), to - from) };
            // By 64 KiB piece: the copy compared with its bytes before the
            // submission (on several threads: gigabytes a frame, bound by
            // memory speed), title memory read only where the GPU wrote.
            #[cfg(feature = "diagnostics")]
            let scanning = std::time::Instant::now();
            let differing = match found {
                Some(found) => found,
                None => self.differing(from, to, before),
            };
            #[cfg(feature = "diagnostics")]
            let syncing = {
                use crate::copystat::{C, add};
                add(C::BackScanUs, scanning.elapsed().as_micros() as u64);
                add(C::BackDiffer, differing.len() as u64);
                std::time::Instant::now()
            };
            // Where the copy changes (the GPU wrote, and below the title's
            // bytes come in), a kept snapshot is no longer current.
            for &(at, n) in &differing {
                self.changed(at, at + n);
            }
            // Sized to each stretch read (`back_piece`): a zeroed 64 KiB per
            // range, most of whose ranges differ nowhere, was most of the
            // work for small ranges.
            let (mut title, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
            for (at, n) in differing {
                // SAFETY: inside the mapping; only the submitting thread
                // writes it.
                let host = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), n) };
                let old = &before[at - from..at - from + n];
                let read = |first: usize, title: &mut [u8]| crate::host::read_into((start + at + first) as *const u8, title);
                let Some((first, n)) = back_piece(host, old, &mut title, &mut mask, &mut runs, read) else {
                    continue;
                };
                // Title memory as read, beside it with the card's bytes put
                // in: only the dwords that differ are written.
                let was: Vec<u8> = title.iter().zip(&mask).map(|(now, changed)| now ^ changed).collect();
                if !runs.is_empty() {
                    written += put_changed(start + at + first, &was[..n], &title[..n]);
                }
            }
            // Our write shows as a title write at the copy's next refresh,
            // which copies those pages once more (some dozens of MB a
            // frame). Asking about the whole range here, to note them
            // current, cost more: 19-31 askings a frame over 110-174 MB of
            // view memory, each a walk of its guards.
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BackSyncUs, syncing.elapsed().as_micros() as u64);
        }
        crate::landreads::fetched_landed(self, (to - from) as u64, written as u64);
        written
    }

    /// Offsets `[from, to)` of the copy are compared with the snapshot: for
    /// the frame line's counts.
    fn compared(&self, from: usize, to: usize) {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackCompared, (to - from) as u64);
        crate::cardclass::moved(crate::cardclass::COMPARED_CPU, self.start as usize + from, to.saturating_sub(from));
        let (bytes, ranges) = if self.window { (2, 5) } else { (3, 6) };
        BACK_CLASS[bytes].fetch_add((to - from) as u64, Ordering::Relaxed);
        BACK_CLASS[ranges].fetch_add(1, Ordering::Relaxed);
        if !self.window && self.len >= 1 << 20 {
            BACK_CLASS[4].fetch_add((to - from) as u64, Ordering::Relaxed);
        }
    }

    /// [`relay`]: the declared range `[address, address + len)` of a copy
    /// in the PC's memory is about to be looked through
    /// (`crate::shadow::find_all`) by the thread that settles: counted as
    /// [`Shadow::copy_back_with`] counts it.
    pub(crate) fn relay_compared(&self, address: usize, len: usize) {
        let (from, to) = self.inside(address, len);
        self.compared(from, to);
    }

    /// [`relay`], for a copy in the PC's memory: offsets `[at, at + n)`
    /// are a 64 KiB piece of a declared range that differed from the
    /// snapshot when it was looked through. What the card wrote there
    /// since the snapshot was last brought up goes into title memory, from
    /// the first to the last such byte, and into the snapshot, so that the
    /// next flight's merge finds only what the card writes from now on.
    /// The copy is read once and never written: a later flight's shaders
    /// may be writing it at this moment. Under the snapshot's lock, which
    /// [`Shadow::merge_under_writes`] holds while it reads title memory
    /// and puts the title's bytes into the copy and the snapshot: the two
    /// never see each other half done. `now` and `title` are scratch
    /// memory. Returns the bytes written to title memory.
    pub(crate) fn relay_merge(&self, at: usize, n: usize, now: &mut Vec<u8>, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let (_mark, piece) = (crate::landreads::mark(crate::landreads::Who::Landing), n);
        let mut snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = snapshot.as_mut() else {
            return 0;
        };
        now.clear();
        now.reserve(n);
        // SAFETY: inside the copy's mapping (checked above), read into
        // room just reserved; the card may write the mapping meanwhile, and
        // each byte read is one it held at some moment.
        unsafe {
            std::ptr::copy_nonoverlapping(self.data.add(at), now.as_mut_ptr(), n);
            now.set_len(n);
        }
        // SAFETY: the snapshot's allocation holds the copy's length
        // (`writing`), and these offsets are in a range declared and not
        // done with, whose bytes it holds; nothing else touches them
        // without the lock held here.
        let held = unsafe { std::slice::from_raw_parts_mut(before.as_mut_ptr().add(at), n) };
        let Some(first) = first_difference(now, held) else {
            return 0;
        };
        let last = last_difference(now, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (now, held) = (&now[first..=last], &mut held[first..=last]);
        title.clear();
        title.resize(n, 0);
        // Title memory not there: looked at again when the next flight
        // that declared the range lands (the snapshot stays as it is).
        if !crate::host::read_into((start + at) as *const u8, title) {
            return 0;
        }
        let was = title.clone();
        if !merge_piece(now, held, title) {
            return 0;
        }
        let put = put_changed(start + at, &was, title);
        crate::landreads::fetched_landed(self, piece as u64, put as u64);
        put
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory) of
    /// `[from, to)` of the copy that differ from `before` (the bytes from
    /// `from` on), as (offset, bytes) in order; compared on several threads
    /// when the range is big.
    fn differing(&self, from: usize, to: usize, before: &[u8]) -> Vec<(usize, usize)> {
        let (start, data) = (self.start as usize, self.data as usize);
        let scan = |a: usize, b: usize| -> Vec<(usize, usize)> {
            let mut found = Vec::new();
            let mut at = a;
            while at < b {
                let n = (PIECE - (start + at) % PIECE).min(b - at);
                // SAFETY: inside the mapping, which nothing writes while a
                // submission's results are compared.
                let host = unsafe { std::slice::from_raw_parts((data + at) as *const u8, n) };
                if host != &before[at - from..at - from + n] {
                    found.push((at, n));
                }
                at += n;
            }
            found
        };
        const PER_THREAD: usize = 16 << 20;
        let threads = ((to - from) / PER_THREAD).clamp(1, 8);
        if threads == 1 {
            return scan(from, to);
        }
        // Cut on piece boundaries, so that every thread sees whole pieces.
        let cut = |i: usize| {
            if i == threads {
                return to;
            }
            let at = from + (to - from) / threads * i;
            (at - (start + at) % PIECE).max(from)
        };
        let scan = &scan;
        std::thread::scope(|s| {
            let parts: Vec<_> = (0..threads)
                .map(|i| {
                    let (a, b) = (cut(i), cut(i + 1));
                    s.spawn(move || scan(a, b))
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|part| match part.join() {
                    Ok(found) => found,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        })
    }

    /// After [`Shadow::copy_back`] of a submission's ranges: every submitted
    /// step that declared one of `ranges` (`(address, end)`, as declared) is
    /// done with it (one submission runs at a time), and the snapshot with
    /// the last range.
    ///
    /// With [`relay`] several submissions may hold a range: `ranges` are
    /// those of one of them (each once), and a range is done with when the
    /// last submission that declared it is ([`Flights`]).
    pub(crate) fn copy_back_done(&self, ranges: &[(usize, usize)]) {
        if self.place.is_some() || self.gpu_only {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if relay() {
            let free = self.flights.lock().unwrap_or_else(|e| e.into_inner()).done(ranges);
            pending.retain(|r| free.binary_search(r).is_err());
        } else {
            pending.retain(|r| !ranges.contains(r));
        }
        let still_pending = !pending.is_empty();
        self.pending_any.store(still_pending, Ordering::Release);
        if still_pending || self.card.is_some() {
            return;
        }
        if keeps() {
            // Kept for the next submission, if it is worth it (a megabyte
            // or more) and there is room.
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if !kept.1 && self.len >= 1 << 20 {
                if KEPT_BYTES.fetch_add(self.len, Ordering::Relaxed) + self.len <= kept_most() {
                    kept.1 = true;
                } else {
                    KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
                }
            }
            if kept.1 {
                return;
            }
            // Given back: nothing of it is current next time. (The lock
            // on the pieces ends here: `copy_back` takes it while it holds
            // the snapshot's.)
            kept.0.clear();
        }
        if let Some(bytes) = self.before.lock().unwrap_or_else(|e| e.into_inner()).take() {
            give_back(bytes);
        }
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
    /// [`Shadow::differing`] cuts them) that hold offsets `[from, to)` of
    /// the copy; `from < to`.
    fn pieces(&self, from: usize, to: usize) -> std::ops::Range<usize> {
        pieces_of(self.start as usize, from, to)
    }

    /// The offsets in the copy that piece `piece` holds.
    fn piece(&self, piece: usize) -> (usize, usize) {
        piece_at(self.start as usize, self.len as usize, piece)
    }

    /// The copy's bytes at offsets `[from, to)` change: a kept snapshot is
    /// not current there any more.
    fn changed(&self, from: usize, to: usize) {
        if !keeps() || from >= to {
            return;
        }
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.0.is_empty() {
            return;
        }
        for piece in self.pieces(from, to) {
            kept.0[piece] = false;
        }
    }

    /// Whether shaders of a submission not yet copied back may be writing
    /// the copy.
    pub(crate) fn writes_pending(&self) -> bool {
        self.pending_any.load(Ordering::Acquire)
    }

    /// Whether one of those submissions may be writing in title memory
    /// `[from, to)`.
    pub(crate) fn writes_pending_in(&self, from: usize, to: usize) -> bool {
        if !self.pending_any.load(Ordering::Acquire) {
            return false;
        }
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would leave
    /// title bytes behind: a range shaders may be writing holds a page the
    /// title wrote since the copy last took it. The answer comes from the
    /// write-watch journal alone, as the submission's one asking left it
    /// (`crate::watch::asked`); where the journal cannot say (memory not
    /// write-watched, a range not asked about) it is yes. A page the copy
    /// never took whole counts as written if the title ever wrote it.
    ///
    /// For submissions sent to the card without a wait
    /// (`crate::host::late`): the ranges are those of flights in the air,
    /// which are then settled before this refresh.
    pub(crate) fn stale_under_writes(&self, address: usize, len: usize) -> bool {
        if !self.pending_any.load(Ordering::Acquire) {
            return false;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        if busy.is_empty() {
            return false;
        }
        if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
            return true;
        }
        let base = start / PAGE;
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        busy.into_iter().any(|(a, e)| match crate::watch::asked(a, e) {
            Some((_, written)) => !stale_pages_in(base, &copied, a, e, &written).is_empty(),
            None => true,
        })
    }

    /// Where [`Shadow::stale_under_writes`] says yes: puts the bytes the
    /// title changed into the copy, in the ranges shaders may be writing,
    /// and only those bytes, so that what the shaders write beside them
    /// stays (`crate::host::late_exact`). For each page of such a range
    /// that the title wrote since the copy last took it, title memory as
    /// it is now is compared with what the copy held when the range was
    /// given to the shaders: the copy's CPU side for a copy in the card's
    /// memory (the changed runs go up before the next submission, each a
    /// copy of its own bytes, `runs_left` of them at most), the snapshot
    /// for the others (the changed bytes go into the copy and into the
    /// snapshot, so the compare after the card ran takes them for the
    /// title's and not the shaders').
    ///
    /// Whether the caller must still settle the flights: the journal
    /// cannot say what was written, a snapshot is missing, or `runs_left`
    /// ran out. Pages done before that stay done.
    pub(crate) fn merge_under_writes(&self, address: usize, len: usize, runs_left: &mut usize) -> bool {
        if !self.pending_any.load(Ordering::Acquire) {
            return false;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        if busy.is_empty() {
            return false;
        }
        if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
            note_stale(0);
            return true;
        }
        // The declared ranges overlap (views of the title's whole heap from
        // dozens of offsets): as one range each page is asked about and
        // compared once. Every byte of it is in a declared range, and of a
        // copy in the PC's memory in the snapshot.
        let busy = if crate::watch::light() { joined(busy) } else { busy };
        let base = start / PAGE;
        UNDER_NS[9].fetch_add(1, Ordering::Relaxed);
        for (a, e) in busy {
            let t = std::time::Instant::now();
            // As the refresh itself asks (`update_free`): the journal if
            // the submission's asking covered the range, else the kernel,
            // else the guards. The journal alone said nothing for copies
            // of view memory, which is guarded and not write-watched, and
            // those were all of run 99's cases: the flights were settled
            // 4-5 times a frame for "0 pages looked at".
            let Some((now, written)) = crate::watch::writes(a, e, true) else {
                note_stale(1);
                return true;
            };
            let t = under_ns(0, t);
            let stale: Vec<usize> = {
                let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                stale_pages_in(base, &copied, a, e, &written)
            };
            UNDER_NS[8].fetch_add(stale.len() as u64, Ordering::Relaxed);
            let t = under_ns(1, t);
            if stale.is_empty() {
                continue;
            }
            // The lock of the copy's reference (the snapshot, or the
            // CPU's side of a copy in the card's memory), from before
            // title memory is read until the title's bytes are in: with
            // the copy-back on its own thread ([`relay`]) that thread
            // puts what the card wrote into title memory and into the
            // reference under the same lock, and a page read before
            // such a merge and compared after it would take the card's
            // bytes for the title's.
            let merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
            let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
            let held = if self.card.is_some() {
                self.data as usize
            } else {
                before.as_mut().map_or(0, |snapshot| snapshot.as_mut_ptr() as usize)
            };
            if held == 0 {
                note_stale(3);
                return true;
            }
            let t = under_ns(2, t);
            // A page's part in the range, compared and put in: the runs it
            // changed; none for a page that is not there (left as it is, and
            // looked at again next time) or that had too many.
            type Done = Option<Vec<(usize, usize)>>;
            let left = std::sync::atomic::AtomicI64::new(*runs_left as i64);
            let over = std::sync::atomic::AtomicBool::new(false);
            let done: Vec<Mutex<Done>> = stale.iter().map(|_| Mutex::new(None)).collect();
            let page_of = |i: usize| -> (usize, usize) { ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e)) };
            let one = |i: usize| {
                let (lo, hi) = page_of(i);
                if lo < hi && !over.load(Ordering::Relaxed) {
                    // SAFETY: the reference holds the copy's bytes at the
                    // copy's offsets, and these are in a declared range; the
                    // locks held above keep out what else writes them, and
                    // no two pages are the same.
                    let runs = unsafe { self.merge_page_under_writes(lo, hi - lo, held as *mut u8, &left) };
                    match runs {
                        Ok(runs) => *done[i].lock().unwrap_or_else(|e| e.into_inner()) = runs,
                        Err(()) => over.store(true, Ordering::Relaxed),
                    }
                }
            };
            // (Not on the threads of `wide`: the thread that waits there
            // takes whatever work comes, and a landing's takes the lock.)
            if stale.len() > 2 && under_wide() {
                crate::land::each_under(stale.len(), &one);
            } else {
                (0..stale.len()).for_each(one);
            }
            let t = under_ns(3, t);
            *runs_left = left.into_inner().max(0) as usize;
            let mut taken = Vec::new();
            // The runs of all the pages, noted at once (`card.dirty` is
            // sorted and joined when it is taken).
            let mut changed: Vec<(usize, usize)> = Vec::new();
            let (mut runs_in, mut bytes_in) = (0u64, 0u64);
            for (i, runs) in done.into_iter().enumerate() {
                let Some(runs) = runs.into_inner().unwrap_or_else(|e| e.into_inner()) else {
                    continue;
                };
                let (lo, hi) = ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e));
                runs_in += runs.len() as u64;
                bytes_in += runs.iter().map(|r| r.1 as u64).sum::<u64>();
                if self.card.is_some() {
                    changed.extend(runs.into_iter().map(|(r, m)| (lo - start + r, lo - start + r + m)));
                }
                // Taken, if the range holds all of the page that is in the
                // copy; else the rest of it is the refresh's, which notes
                // only whole pages, and the page is looked at again.
                if lo < hi && (stale[i] * PAGE).max(start) >= a && ((stale[i] + 1) * PAGE).min(end) <= e {
                    taken.push(stale[i]);
                }
            }
            MERGED[1].fetch_add(runs_in, Ordering::Relaxed);
            MERGED[2].fetch_add(bytes_in, Ordering::Relaxed);
            self.card_changed_runs(changed.into_iter());
            drop(before);
            drop(merging);
            {
                let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                for page in taken {
                    if let Some(at) = copied.get_mut(page - base) {
                        *at = now;
                    }
                }
            }
            under_ns(4, t);
            if over.into_inner() {
                note_stale(2);
                return true;
            }
        }
        false
    }

    /// Of [`Shadow::merge_under_writes`]: title memory `[lo, lo + n)`, in one
    /// page, compared with the reference, which begins at `held`, and put in.
    /// The runs that changed, none if it cannot be read, and an error if
    /// there were more to copy one by one than `left`.
    ///
    /// # Safety
    /// The reference holds the copy's length, and nothing else writes these
    /// bytes of it during the call.
    unsafe fn merge_page_under_writes(
        &self,
        lo: usize,
        n: usize,
        held: *mut u8,
        left: &std::sync::atomic::AtomicI64,
    ) -> Result<Option<Vec<(usize, usize)>>, ()> {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        // (A refresh's read, under shader writes: `crate::landreads`.)
        let _mark = crate::landreads::mark(crate::landreads::Who::Refresh);
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let title = &mut title[..n];
            let t = std::time::Instant::now();
            if !crate::host::read_into(lo as *const u8, title) {
                return Ok(None);
            }
            let t = under_ns(5, t);
            let _compared = Compared(t);
            MERGED[0].fetch_add(1, Ordering::Relaxed);
            let at = lo - self.start as usize;
            // SAFETY: the caller's.
            let held = unsafe { std::slice::from_raw_parts_mut(held.add(at), n) };
            if self.card.is_some() {
                // Whole words go up as pairs, all of them in one
                // dispatch: only what is a copy of its own counts.
                // Compared and put in, in one pass ([`under_fused`]), where
                // the most copies of their own the page can have are left
                // to take: they are taken first, and what is not used is
                // given back. (Whole words at word offsets of the copy: a
                // copy of its own is a run of more than 256 bytes.)
                let most = (n / 260 + 1) as i64;
                let fused = crate::host::words_under()
                    && under_fused()
                    && !crate::host::upcheck::on()
                    && at.is_multiple_of(4)
                    && lo.is_multiple_of(4)
                    && n.is_multiple_of(4)
                    && {
                        if left.fetch_sub(most, Ordering::Relaxed) >= most {
                            true
                        } else {
                            left.fetch_add(most, Ordering::Relaxed);
                            false
                        }
                    };
                let runs = if fused {
                    word_runs_put(lo, title, held)
                } else if crate::host::words_under() {
                    word_runs(lo, title, held)
                } else {
                    changed_runs(title, held)
                };
                let own = |&&(r, m): &&(usize, usize)| !crate::host::words_under() || !crate::host::goes_as_words(at + r, m);
                let copies = runs.iter().filter(own).count() as i64;
                if fused {
                    debug_assert!(copies <= most);
                    left.fetch_add(most - copies, Ordering::Relaxed);
                    return Ok(Some(runs));
                }
                if copies > 0 && left.fetch_sub(copies, Ordering::Relaxed) < copies {
                    return Err(());
                }
                let was = (!runs.is_empty() && crate::host::upcheck::on()).then(|| held.to_vec());
                if !fused {
                    for &(r, m) in &runs {
                        held[r..r + m].copy_from_slice(&title[r..r + m]);
                    }
                }
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at, &was, held);
                }
                return Ok(Some(runs));
            }
            let runs = changed_runs(title, held);
            for &(r, m) in &runs {
                // SAFETY: inside the copy's mapping. The card may be
                // writing the copy beside these bytes; they are
                // written here and nothing around them.
                unsafe { std::ptr::copy_nonoverlapping(title.as_ptr().add(r), self.data.add(at + r), m) };
                held[r..r + m].copy_from_slice(&title[r..r + m]);
            }
            Ok(Some(runs))
        })
    }

    /// At submission: copies what changed of `[address, address + len)`
    /// since it was last copied (all of it if the memory is not
    /// write-watched). Returns the bytes copied.
    pub(crate) fn update(&self, address: usize, len: usize) -> usize {
        // `VICTORY_SOFT_WALK=verify`: this refresh was said to have nothing
        // new by the walk ([`Shadow::nothing_new`]).
        let walked = crate::watch::soft_walk() == 1 && {
            let mut said = self.walk_said.lock().unwrap_or_else(|e| e.into_inner());
            let at = said.iter().position(|&s| s == (address, len));
            at.map(|at| said.swap_remove(at)).is_some()
        };
        let walk_began = walked.then(std::time::Instant::now);
        let copied = self.update_walked(address, len);
        // `VICTORY_CARD_CLASS`: the bytes copied, by the classes of the range.
        if copied > 0 && crate::cardclass::census() {
            let (from, to) = (address.max(self.start as usize), (address + len).min((self.start + self.len) as usize));
            crate::cardclass::moved_part(crate::cardclass::COPIES, from, to.saturating_sub(from), copied as u64);
        }
        if let Some(began) = walk_began {
            SOFT_WALK[4].fetch_add(1, Ordering::Relaxed);
            SOFT_WALK[7].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if copied > 0 {
                SOFT_WALK[5].fetch_add(1, Ordering::Relaxed);
                SOFT_WALK[6].fetch_add(copied as u64, Ordering::Relaxed);
            }
        }
        copied
    }

    /// [`Shadow::update`], the walk's check apart.
    fn update_walked(&self, address: usize, len: usize) -> usize {
        // In place: the card reads title memory itself. Only the GPU's
        // memory: the title wrote nothing there.
        if self.place.is_some() || self.gpu_only || crate::watch::gpu_only(address, address + len) {
            return 0;
        }
        // A first copy handed to a kept thread at the window's making: done
        // with before this refresh looks at a page ([`Shadow::ahead_settle`]).
        let _users = self.enter();
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return 0;
        }
        // An arena that is its own CPU side ([`arena_staging`]): nothing to
        // copy, what changed since the last refresh goes up.
        if let Some(own) = self.own_side() {
            return self.own_refresh(own, from - start, to - start, false);
        }
        let began = std::time::Instant::now();
        let copied = self.update_in(from, to);
        if copied > 0 {
            self.count_copy(copied, began.elapsed());
        }
        // `VICTORY_COPY_CENSUS`: every refresh timed, those that took nothing
        // too.
        if census() != 0 {
            let (k, ns) = (self.kind(), began.elapsed().as_nanos() as u64);
            census_time(k, T_REFRESHES, 1);
            census_time(k, T_ALL, ns);
            if copied == 0 {
                census_time(k, T_NOTHING, 1);
                census_time(k, T_NOTHING_NS, ns);
            }
        }
        copied
    }

    /// The copy's kind on the copies line ([`kinds_line`]): in the card's
    /// memory (0), a title buffer's in the PC's memory (1), a window outside
    /// buffers (2).
    fn kind(&self) -> usize {
        if self.card.is_some() {
            0
        } else if self.window {
            2
        } else {
            1
        }
    }

    /// The [`census`] of a refresh's `runs` (from, to, known) before they
    /// are taken: their bytes by reason (`again`: the pages taken again,
    /// with the asking that took them before; `parts`: their parts taken),
    /// and in a sampled refresh the bytes compared and found as they were.
    /// `whole`: the range is not watched, all of it taken.
    fn census_runs(&self, runs: &[(usize, usize, bool)], again: &[(usize, u64)], parts: &[u16], whole: bool) {
        const PART: usize = PAGE / 16;
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let began = std::time::Instant::now();
        let start = self.start as usize;
        // (Not of a window in card memory the CPU maps: slow to read. Nor of
        // what has no copy of its own.)
        let compares = census_sampled() && !self.mapped && self.place.is_none() && !self.gpu_only;
        let mut counts = [[0u64; 3]; CENSUS_REASONS];
        let mut mark = None;
        for &(a, b, known) in runs {
            let mut at = a;
            while at < b {
                let page = at / PAGE;
                let next = ((page + 1) * PAGE).min(b);
                let reason = if whole {
                    C_WHOLE
                } else if !known {
                    C_FIRST
                } else {
                    match again.binary_search_by_key(&page, |w| w.0) {
                        Ok(i) => {
                            let (block, taken) = (page * PAGE, again[i].1);
                            let stamped = crate::soft::stamp_of(page).is_some_and(|stamp| stamp > taken);
                            let view = crate::watch::viewed(block, block + PAGE);
                            census_reason(parts.get(i).copied().unwrap_or(u16::MAX), stamped, view, view && crate::watch::guarded(block, block + PAGE))
                        }
                        Err(_) => C_PARTS,
                    }
                };
                counts[reason][0] += (next - at) as u64;
                if compares {
                    // (Read as the copy reads: a guarded page this touches is
                    // the echo's, `crate::landreads`.)
                    mark.get_or_insert_with(|| crate::landreads::mark(crate::landreads::Who::Refresh));
                    let same = TITLE.with_borrow_mut(|title| {
                        title.resize(PAGE, 0);
                        let title = &mut title[..next - at];
                        // (Pages that are not there read as zeros, as the copy's.)
                        crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, next - at, false);
                        // SAFETY: inside the copy's mapping (the runs lie in the
                        // buffer); this refresh is the only one of the range.
                        let held = unsafe { std::slice::from_raw_parts(self.data.add(at - start).cast_const(), next - at) };
                        same_parts(title, held, PART)
                    });
                    counts[reason][1] += (next - at) as u64;
                    counts[reason][2] += same as u64;
                }
                at = next;
            }
        }
        drop(mark);
        census_time(self.kind(), T_CENSUS, began.elapsed().as_nanos() as u64);
        let k = self.kind() * CENSUS_REASONS * 3;
        for (r, c) in counts.iter().enumerate() {
            for (j, &n) in c.iter().enumerate() {
                if n != 0 {
                    CENSUS[k + r * 3 + j].fetch_add(n, Ordering::Relaxed);
                }
            }
        }
    }

    /// A part of `bytes` of a page held in part was as a refresh had taken
    /// it ([`PARTS_AS_IT_WAS`]).
    fn count_part(&self, bytes: usize) {
        let kind = if self.card.is_some() {
            usize::from(!self.card_owns.load(Ordering::Relaxed))
        } else if self.window {
            3
        } else {
            2
        };
        PARTS_AS_IT_WAS[kind * 2].fetch_add(1, Ordering::Relaxed);
        PARTS_AS_IT_WAS[kind * 2 + 1].fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// The copy's part in the frame line's "copies by kind" ([`kinds_line`]).
    fn count_copy(&self, bytes: usize, took: std::time::Duration) {
        let kind = if self.card.is_some() {
            0
        } else if self.window {
            2
        } else {
            1
        };
        let us = took.as_micros() as u64;
        KINDS[kind * 2].fetch_add(bytes as u64, Ordering::Relaxed);
        KINDS[kind * 2 + 1].fetch_add(us, Ordering::Relaxed);
        // Could be in place (`crate::inplace`): in the PC's memory, never
        // given to shaders to write, not a view of physical pages.
        if kind != 0
            && !self.mapped
            && !self.written()
            && crate::inplace::cover(self.start as usize, self.len as usize) == crate::inplace::Cover::None
        {
            KINDS[6].fetch_add(bytes as u64, Ordering::Relaxed);
            KINDS[7].fetch_add(us, Ordering::Relaxed);
        }
        // `VICTORY_SYNC_TELL_COUNT=1` (counters only): the window's bytes by
        // how its title memory is mapped, and for single pages scattered
        // whether those up to the known reach are one run.
        if kind == 2 && crate::synctell::counting() {
            let (start, len) = (self.start as usize, self.len as usize);
            let mapped = crate::inplace::mapped(start, len);
            let reach = self.reach.load(Ordering::Relaxed) as usize;
            let to_reach = (mapped == crate::inplace::Mapped::Pages { run: false } && reach > start && reach < start + len)
                .then(|| crate::inplace::mapped(start, reach - start));
            crate::synctell::mapping_counted(bytes as u64, mapped, to_reach);
        }
    }

    /// [`Shadow::update`] of `[from, to)`, inside the copy.
    fn update_in(&self, from: usize, to: usize) -> usize {
        if !self.pending_any.load(Ordering::Acquire) {
            return self.update_free(from, to);
        }
        let mut busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .filter(|&(a, e)| a < to && e > from)
            .collect();
        if !busy.is_empty() {
            // Around ranges shaders are writing: the gaps, each as below
            // (in the world most submissions have such ranges; copying the
            // gaps whole cost ~1 s per frame).
            busy.sort_unstable();
            let (mut at, mut bytes) = (from, 0);
            for (a, e) in busy {
                if a > at {
                    bytes += self.update_free(at, a);
                }
                at = at.max(e);
            }
            if at < to {
                bytes += self.update_free(at, to);
            }
            return bytes;
        }
        self.update_free(from, to)
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would copy
    /// nothing, and knows it without asking anything
    /// (`crate::watch::nothing_new`). `false` if it would have to ask.
    pub(crate) fn nothing_new(&self, address: usize, len: usize) -> bool {
        if self.place.is_some() || self.gpu_only || crate::watch::gpu_only(address, address + len) {
            return true;
        }
        // (Counted in while it reads the stamps: a copy of streamed bytes
        // does not begin meanwhile, [`Shadow::run_streamed`].)
        let _users = self.users_in();
        // A first copy handed to a kept thread and not yet seen by a refresh
        // ([`copy_ahead`]), or a copy of streamed bytes ([`copy_streamed`]):
        // its pages may be stamped with their bytes not in yet, so nothing is
        // said from the stamps; [`Shadow::update`] waits for it (or takes it
        // back) and then looks.
        if self.ahead.load(Ordering::Acquire) != AHEAD_IDLE {
            return false;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return true;
        }
        // An arena that is its own CPU side: nothing changed in it since the
        // last refresh and every page was taken.
        if let Some(own) = self.own_side() {
            let pages = own.0.lock().unwrap_or_else(|e| e.into_inner());
            return pages.saved.is_empty() && pages.taken_count == pages.taken.len();
        }
        // Ranges wholly covered by an in-flight shader write are skipped by
        // `update_in` without reading or copying anything; partial overlaps
        // still ask gap by gap. Skip locking `pending` when no shader writes
        // are in flight on this copy.
        if self.pending_any.load(Ordering::Acquire) {
            let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let mut overlapping = false;
            for &(a, e) in pending.iter() {
                if a <= from && e >= to {
                    return true;
                }
                if a < to && e > from {
                    overlapping = true;
                }
            }
            if overlapping {
                return false;
            }
        }
        if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
            return false;
        }
        // Taken whole and nothing noted since in its part of the address
        // space: said without the copy's pages and their notes. (`ranged`
        // goes up only after the bytes are in, so it may be read alone.)
        let ranged = self.ranged(from, to);
        match crate::watch::nothing_new_quick(from, to, ranged) {
            Some(false) => return false,
            Some(true) => {
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from) as u64);
                }
                return true;
            }
            None => {}
        }
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        // Round 20, `VICTORY_SOFT_WALK`: a range the runtime's table shows,
        // its pages looked at one by one (`crate::watch::nothing_new_quick`
        // left it to this only with the switch).
        if crate::watch::soft_walk() != 0 && crate::soft::involved(from, to) {
            let began = std::time::Instant::now();
            let said = crate::watch::nothing_new_soft_walk(from, to, start / PAGE, &copied, ranged);
            drop(copied);
            SOFT_WALK[0].fetch_add(1, Ordering::Relaxed);
            SOFT_WALK[1].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if !said {
                return false;
            }
            SOFT_WALK[2].fetch_add(1, Ordering::Relaxed);
            SOFT_WALK[3].fetch_add((to - from) as u64, Ordering::Relaxed);
            if crate::watch::soft_walk() == 1 {
                // `verify`: refreshed all the same ([`Shadow::update`] counts
                // what it took).
                // (Said and never refreshed after, the oldest go: kept short.)
                let mut said = self.walk_said.lock().unwrap_or_else(|e| e.into_inner());
                if said.len() >= 64 {
                    said.drain(..32);
                }
                said.push((address, len));
                return false;
            }
            return true;
        }
        let same = crate::watch::nothing_new(from, to, start / PAGE, &copied, ranged);
        #[cfg(feature = "diagnostics")]
        if same {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from) as u64);
        }
        same
    }

    /// The latest asking after which a range that holds `[from, to)` was
    /// taken whole (0: none is known). Lock-free seqlock read so concurrent
    /// `nothing_new` calls never contend on a mutex or dirty a shared cache
    /// line.
    fn ranged(&self, from: usize, to: usize) -> u64 {
        let n = taken_views();
        loop {
            let s0 = self.ranged_seq.load(Ordering::Acquire);
            if s0 == 0 {
                return 0;
            }
            if s0 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let mut best = 0u64;
            for slot in &self.ranged_slots[..n] {
                let a = slot.0.load(Ordering::Relaxed);
                let b = slot.1.load(Ordering::Relaxed);
                let now = slot.2.load(Ordering::Relaxed);
                if a <= from && to <= b && now > best {
                    best = now;
                }
            }
            std::sync::atomic::fence(Ordering::Acquire);
            if self.ranged_seq.load(Ordering::Relaxed) == s0 {
                count_taken_view(best != 0);
                return best;
            }
        }
    }

    /// `[from, to)` was taken whole after asking `now`: noted in
    /// [`Shadow::ranged`]'s slots (the caller holds `copied`'s lock).
    fn note_ranged(&self, from: usize, to: usize, now: u64) {
        let n = taken_views();
        let mut ranged = self.ranged.lock().unwrap_or_else(|e| e.into_inner());
        let update_longest = to - from >= ranged[1].1 - ranged[1].0;
        // The slot of the last one: 0, as before with two; with more, the
        // one that holds this range already, else the oldest of them.
        let last = if n <= 2 { 0 } else { recent_slot(&ranged[..n], from, to) };
        ranged[last] = (from, to, now);
        if update_longest {
            ranged[1] = (from, to, now);
        }
        let seq = self.ranged_seq.load(Ordering::Relaxed);
        self.ranged_seq.store(seq + 1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        for i in [last, 1] {
            if i == 1 && !update_longest {
                continue;
            }
            self.ranged_slots[i].0.store(ranged[i].0, Ordering::Relaxed);
            self.ranged_slots[i].1.store(ranged[i].1, Ordering::Relaxed);
            self.ranged_slots[i].2.store(ranged[i].2, Ordering::Relaxed);
        }
        self.ranged_seq.store(seq + 2, Ordering::Release);
    }

    /// [`Shadow::update`] of `[from, to)` (inside the buffer) where no
    /// shader writes.
    fn update_free(&self, from: usize, to: usize) -> usize {
        if self.watched.load(Ordering::Relaxed) != NOT_WATCHED {
            // `VICTORY_SYNC_TELL=1` (`crate::synctell`): a window all of whose
            // pages are the runtime's table's, settled, answered from what was
            // told, part by part, with no asking. Anything else as before.
            if self.window
                && crate::synctell::recording()
                && crate::synctell::telling()
                && let Some(copied) = self.update_told(from, to)
            {
                return copied;
            }
            #[cfg(feature = "diagnostics")]
            let asking = std::time::Instant::now();
            // `VICTORY_COPY_CENSUS`: the asking (and the guards it sets
            // again) timed apart from the taking.
            let census_at = (census() != 0).then(|| (std::time::Instant::now(), crate::watch::protect_spent()));
            let answer = crate::watch::writes(from, to, true);
            let census_at = census_at.map(|(at, protects)| {
                let now = std::time::Instant::now();
                let (k, ns) = (self.kind(), (now - at).as_nanos() as u64);
                census_time(k, T_ASKING, ns);
                // (What the runtime's table answers alone: `crate::soft::writes`.)
                if crate::soft::all(from, to) && crate::soft::involved(from, to) {
                    census_time(k, T_TABLE_ASKS, 1);
                    census_time(k, T_TABLE_ASK_NS, ns);
                }
                (now, protects)
            });
            #[cfg(feature = "diagnostics")]
            let taking = {
                let now = std::time::Instant::now();
                UPDATE_NS[0].fetch_add((now - asking).as_nanos() as u64, Ordering::Relaxed);
                UPDATE_NS[2].fetch_add(1, Ordering::Relaxed);
                now
            };
            if let Some((now, written)) = answer {
                // (A range whose blocks rest after a write has no guard now.)
                let guarded = crate::watch::guarded(from, to) || self.watched.load(Ordering::Relaxed) == GUARDED;
                self.watched.store(if guarded { GUARDED } else { 1 }, Ordering::Relaxed);
                // `VICTORY_SYNC_TELL_CHECK=1`: the told answer, made after the
                // asking's (stamps only grow: it misses nothing the asking
                // found), to compare with what the asking's refresh takes.
                let told = if self.window && crate::synctell::recording() && crate::synctell::checking() {
                    crate::synctell::answer(from, to)
                } else {
                    None
                };
                let copied = self.copy_stale(from, to, now, &written, crate::watch::parts_written, told.as_ref(), false);
                if let Some((at, protects)) = census_at {
                    let k = self.kind();
                    census_time(k, T_TAKING, at.elapsed().as_nanos() as u64);
                    let now = crate::watch::protect_spent();
                    census_time(k, T_PROTECT_NS, now.0 - protects.0);
                    census_time(k, T_PROTECTS, now.1 - protects.1);
                }
                #[cfg(feature = "diagnostics")]
                UPDATE_NS[1].fetch_add(taking.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.refresh_check(from, to, now, &written);
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
                }
                return copied;
            }
            self.watched.store(NOT_WATCHED, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::WholeBytes, (to - from) as u64);
        if crate::synctell::recording() {
            crate::synctell::count_forced((self.start, self.len), self.window, from, to);
            if self.window && crate::synctell::counting() {
                self.count_reach(&[(from, to, false)]);
            }
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        // `VICTORY_COPY_CENSUS`: not watched, all of it taken.
        let census_at = (census() != 0 && !AHEAD_HERE.get()).then(|| {
            let at = std::time::Instant::now();
            self.census_runs(&[(from, to, true)], &[], &[], true);
            (at, std::time::Instant::now())
        });
        self.copy(from, to);
        if let Some((at, own)) = census_at {
            census_time(self.kind(), T_TAKING, at.elapsed().as_nanos() as u64);
            census_time(self.kind(), T_OWN, own.elapsed().as_nanos() as u64);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::whole(from, to - from, started.elapsed().as_micros() as u64);
        to - from
    }

    /// `VICTORY_SYNC_TELL=1`: [`Shadow::update_free`] of `[from, to)` from
    /// what was told (`crate::synctell::answer`), if every page of it is the
    /// runtime's table's and settled: the pages stamped since the copy took
    /// them, as the asking would say, and of each only the parts the stamps
    /// since were for (the asking's answer takes such a page whole). `None`:
    /// nothing was asked or copied; asked as before.
    fn update_told(&self, from: usize, to: usize) -> Option<usize> {
        let told = crate::synctell::answer(from, to)?;
        // (As after an asking. The table's pages are not view memory.)
        let guarded = crate::watch::guarded(from, to) || self.watched.load(Ordering::Relaxed) == GUARDED;
        self.watched.store(if guarded { GUARDED } else { 1 }, Ordering::Relaxed);
        let (now, written) = (told.now(), told.written());
        let copied = self.copy_stale(from, to, now, &written, |again| told.parts(again), None, true);
        self.refresh_check(from, to, now, &written);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
        }
        Some(copied)
    }

    /// Diagnostic (`VICTORY_REFRESH_CHECK=1`; off by default): after a
    /// refresh of `[from, to)` that trusted the write watch or the guards,
    /// the first 256 bytes of every 64 KiB block of it are read from title
    /// memory and compared with the copy. A block that differs on three
    /// refreshes in a row was changed with nothing to tell of it (a write
    /// through another view of its pages, as DirectStorage's page
    /// destinations make) and the card reads old bytes there: said with
    /// the copy and the address. One that differs once is a write of the
    /// title's that arrived between the refresh and the look.
    fn refresh_check(&self, from: usize, to: usize, now: u64, written: &[(usize, u64)]) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_CHECK").is_some_and(|v| v == "1")) {
            return;
        }
        const SAMPLE: usize = 256;
        // Blocks found differing: how many refreshes in a row.
        static DIFFERING: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
        static SAID: AtomicU64 = AtomicU64::new(0);
        let start = self.start as usize;
        let mut title = [0u8; SAMPLE];
        let mut at = from;
        while at < to {
            let n = SAMPLE.min(to - at);
            if crate::host::read_into(at as *const u8, &mut title[..n]) {
                // SAFETY: `[from, to)` lies inside the buffer (`update`),
                // so these bytes are inside the copy's mapping.
                let copy = unsafe { std::slice::from_raw_parts(self.data.add(at - start).cast_const(), n) };
                let mut map = DIFFERING.lock().unwrap_or_else(|e| e.into_inner());
                let map = map.get_or_insert_with(Default::default);
                if copy == &title[..n] {
                    map.remove(&at);
                } else {
                    let times = map.entry(at).or_insert(0);
                    *times += 1;
                    if *times == 3 {
                        let said = SAID.fetch_add(1, Ordering::Relaxed) + 1;
                        if said <= 64 || said.is_power_of_two() {
                            // What decided the refresh of this page: the
                            // asking's answer for it, when the copy last took
                            // it, the range taken whole, the runtime's table,
                            // and the guards at every address that shows its
                            // physical page.
                            let page = at / PAGE;
                            let answered = written.iter().find(|w| w.0 == page).map(|w| w.1);
                            let taken = self.copied.lock().unwrap_or_else(|e| e.into_inner()).get(page - start / PAGE).copied();
                            let ranged = self.ranged(from, to);
                            let views: Vec<String> = crate::inplace::pages_of(page * PAGE)
                                .into_iter()
                                .map(|view| format!("{view:#x}:{}", crate::watch::block_state(view)))
                                .collect();
                            tracing::warn!(
                                said,
                                copy = self.id,
                                copy_start = format_args!("{start:#x}"),
                                copy_bytes = self.len,
                                address = format_args!("{at:#x}"),
                                refreshed = format_args!("{from:#x}..{to:#x}"),
                                on_the_card = self.card.is_some(),
                                window = self.window,
                                asking = now,
                                answered = ?answered,
                                taken = ?taken,
                                ranged,
                                stamp = ?crate::soft::stamp_of(page),
                                here = %crate::watch::block_state(page * PAGE),
                                views = ?views,
                                title_zeros = title[..n].iter().all(|&b| b == 0),
                                copy_zeros = copy.iter().all(|&b| b == 0),
                                "a host copy of title memory is stale after its refresh, three times in a row:                                  the memory changed with nothing to tell of it (VICTORY_REFRESH_CHECK=1)"
                            );
                        }
                    }
                }
            }
            // The first bytes of the next 64 KiB block.
            at = (at / PAGE + 1) * PAGE;
        }
    }

    /// Diagnostics (`crate::watchdraw`'s stale reads): what the copy is, and
    /// what decides the refresh of the page at title address `at`: where the
    /// copy lies, whether it is watched, the asking after which the copy last
    /// took the page, and the ranges taken whole that hold it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn stale_story(&self, at: usize) -> String {
        let start = self.start as usize;
        let taken = at
            .checked_sub(start / PAGE * PAGE)
            .and_then(|off| self.copied.lock().unwrap_or_else(|e| e.into_inner()).get(off / PAGE).copied());
        let ranged = self.ranged(at, at + 1);
        format!(
            "copy {} {start:#x}+{:#x}: on the card {}, window {}, watched {}, written by shaders {}, page taken after asking {taken:?}, range taken whole after {ranged}",
            self.id,
            self.len,
            self.card.is_some(),
            self.window,
            self.watched.load(Ordering::Relaxed),
            self.written(),
        )
    }

    /// Copies the pages of `[from, to)` written after their last copy
    /// (`written`: last writes by page, in page order; `now`: this
    /// asking), whole pages within the buffer; of pages taken before, the
    /// parts `parts_of` gives (`crate::watch::parts_written`, or the told
    /// answer's: `told_path`, `VICTORY_SYNC_TELL`). With `check`
    /// (`VICTORY_SYNC_TELL_CHECK=1`): what the told answer would have left
    /// is compared before and after.
    #[allow(clippy::too_many_arguments)]
    fn copy_stale(
        &self,
        from: usize,
        to: usize,
        now: u64,
        written: &[(usize, u64)],
        parts_of: impl FnOnce(&[(usize, u64)]) -> Vec<u16>,
        check: Option<&crate::synctell::Answer>,
        told_path: bool,
    ) -> usize {
        let base = self.start as usize / PAGE;
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let mut writes = written.iter().peekable();
        // Pages the range holds in part are never noted in `copied`, and
        // were copied again at every refresh of the range, written or not:
        // of the heap's buffer views alone two ends for each of 4,400
        // copies, every frame. A range that was taken whole, and not written
        // since, is as it was.
        let ranged = if crate::watch::light() { self.ranged(from, to) } else { 0 };
        let (mut runs, mut run) = (Vec::new(), None::<(usize, bool)>);
        // Pages taken before and written since: in the order of their runs.
        let mut again_at: Vec<(usize, u64)> = Vec::new();
        let last = (to - 1) / PAGE;
        // A page the range holds in part (its first and its last at most) is
        // not noted in `copied`: what of it a refresh took, and after which
        // asking, is noted in `part_taken` instead. Taken again only if the
        // part asked for is not within it, or the journal has a write in it
        // after that asking: the rule `copied` is for whole pages
        // ([`part_taken_on`]). Round 13's "phantom refreshes": small ranges
        // (constant buffers) of pages never taken whole were copied, and for
        // memory the card owns compared and their guards opened and set
        // again, at every refresh, nothing written.
        let (copy_start, copy_end) = (self.start as usize, (self.start + self.len) as usize);
        let in_part = |page: usize| !((page * PAGE).max(copy_start) >= from && ((page + 1) * PAGE).min(copy_end) <= to);
        let part_of = |page: usize| ((page * PAGE).max(from), ((page + 1) * PAGE).min(to));
        let edges = [from / PAGE, last];
        let mut held_parts =
            (in_part(edges[0]) || in_part(edges[1])).then(|| self.part_taken.lock().unwrap_or_else(|e| e.into_inner()));
        // The pages held in part whose part is as it was: not taken.
        let mut as_it_was: [Option<usize>; 2] = [None, None];
        if let Some(held) = held_parts.as_ref() {
            for (k, &page) in edges.iter().enumerate() {
                if (k == 1 && page == edges[0]) || !in_part(page) {
                    continue;
                }
                let write = written.binary_search_by_key(&page, |w| w.0).map_or(0, |i| written[i].1);
                let taken = copied[page - base].max(ranged);
                // (Not to be taken anyway.)
                if !(taken == 0 || write > taken) {
                    continue;
                }
                let Some(&(a, b, was)) = held.get(&page) else {
                    continue;
                };
                let (lo, hi) = part_of(page);
                if !(a <= lo && hi <= b) {
                    continue;
                }
                if write <= was || crate::watch::parts_written(&[(page, was)])[0] & parts_mask(page, lo, hi) == 0 {
                    as_it_was[k] = Some(page);
                    self.count_part(hi - lo);
                }
            }
            if !part_taken_on() {
                as_it_was = [None, None];
            }
        }
        for page in from / PAGE..=last {
            let write = match writes.peek() {
                Some(&&(p, w)) if p == page => {
                    writes.next();
                    w
                }
                _ => 0,
            };
            let at = &mut copied[page - base];
            let taken = (*at).max(ranged);
            if (taken == 0 || write > taken) && !as_it_was.contains(&Some(page)) {
                // A page only partly in the range is copied in part: it
                // stays stale for the rest, and what was taken is noted.
                if !in_part(page) {
                    *at = now;
                    if let Some(held) = held_parts.as_mut() {
                        held.remove(&page);
                    }
                } else if let Some(held) = held_parts.as_mut() {
                    let (lo, hi) = part_of(page);
                    // (A part noted before, as it was until this asking, and
                    // meeting this one: both are as of this asking.)
                    let noted = match held.get(&page) {
                        Some(&(a, b, was)) if write <= was && a <= hi && lo <= b => (a.min(lo), b.max(hi), now),
                        _ => (lo, hi, now),
                    };
                    held.insert(page, noted);
                }
                // Cut where pages taken before meet pages never taken.
                let again = taken != 0;
                if again {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = run
                    && known != again
                {
                    runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    run = None;
                }
                run.get_or_insert((page, again));
            } else if let Some((first, known)) = run.take() {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
            }
        }
        drop(held_parts);
        // Cut to the range: next to it shaders may be writing the copy.
        if let Some((first, known)) = run {
            runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
        }
        let parts = parts_of(&again_at);
        let runs = by_parts(runs, &again_at, &parts);
        // `crate::synctell`'s counts (its switches; nothing without), and
        // with its checker the bytes the told answer would leave, as the copy
        // holds them before this refresh (not of a window in card memory the
        // CPU maps: slow to read).
        let mut held: Vec<(usize, Vec<u8>)> = Vec::new();
        if crate::synctell::recording() {
            crate::synctell::count((self.start, self.len), self.window, now, &runs, &again_at, told_path);
            if told_path {
                crate::synctell::saved(self.window, &again_at, None, &parts, from, to);
            }
            if let Some(told) = check {
                let would = told.parts(&again_at);
                crate::synctell::saved(self.window, &again_at, Some(parts.as_slice()), &would, from, to);
                if !self.mapped {
                    let start = self.start as usize;
                    const PART: usize = PAGE / 16;
                    for ((&(page, _), &asked), &wanted) in again_at.iter().zip(&parts).zip(&would) {
                        for k in (0..16).filter(|k| (asked & !wanted) >> k & 1 != 0) {
                            let (a, b) = ((page * PAGE + k * PART).max(from), (page * PAGE + (k + 1) * PART).min(to));
                            if a < b {
                                // SAFETY: inside the copy's mapping (`[from,
                                // to)` lies in the buffer); this refresh is
                                // the only one of the range.
                                let bytes = unsafe { std::slice::from_raw_parts(self.data.add(a - start).cast_const(), b - a) };
                                held.push((a, bytes.to_vec()));
                            }
                        }
                    }
                }
            }
        }
        // `VICTORY_SYNC_TELL_COUNT=1` (`crate::synctell`): the reach of root
        // views, and the table's pages the asking found written compared part
        // by part with the copy, before it takes them. Counted only: what is
        // copied is as without.
        if crate::synctell::counting() {
            if self.window {
                self.count_reach(&runs);
            }
            if !told_path {
                self.count_table_parts(from, to, &again_at, &parts);
            }
        }
        // `VICTORY_COPY_CENSUS` (counters only): why the runs are taken, and
        // in a sampled refresh what of them was as it was.
        if census() != 0 && !AHEAD_HERE.get() {
            self.census_runs(&runs, &again_at, &parts, false);
        }
        // `VICTORY_ECHO_QUIET`: what this refresh does with landed pages
        // (refreshes of the copy are one at a time: its lock is held).
        self.echo_decide();
        // For the long-frame line: pages never taken against pages taken
        // again, of the refreshes (a first copy ahead counts as its own).
        if !AHEAD_HERE.get() {
            let (mut first, mut again) = (0u64, 0u64);
            for &(a, b, known) in &runs {
                if known {
                    again += (b - a) as u64;
                } else {
                    first += (b - a) as u64;
                }
            }
            if first > 0 {
                TAKEN_ALL[0].fetch_add(first, Ordering::Relaxed);
            }
            if again > 0 {
                TAKEN_ALL[1].fetch_add(again, Ordering::Relaxed);
                // Round 16: against DirectStorage's reads (`crate::streamed`).
                crate::streamed::count_again(&runs, &again_at);
            }
        }
        // Tests: the pages are stamped, their bytes not in yet.
        #[cfg(test)]
        if let Some(mut hook) = STAMPED_IN_TEST.take() {
            hook();
            STAMPED_IN_TEST.set(Some(hook));
        }
        let bytes = self.take_all(runs);
        self.echo_now.store(ECHO_COMPARE, Ordering::Relaxed);
        // The checker: what changed of what the told answer would have left.
        let mut missed: Vec<(usize, usize)> = Vec::new();
        let compared: usize = held.iter().map(|h| h.1.len()).sum();
        for (a, was) in &held {
            // SAFETY: as where it was read.
            let now_held = unsafe { std::slice::from_raw_parts(self.data.add(a - self.start as usize).cast_const(), was.len()) };
            if now_held != &was[..] {
                match missed.last_mut() {
                    Some((at, len)) if *at + *len == *a => *len += was.len(),
                    _ => missed.push((*a, was.len())),
                }
            }
        }
        if crate::watch::light() {
            // All of the range is in the copy as of this asking.
            self.note_ranged(from, to, now);
        }
        if check.is_some() {
            // (Said with the copy's lock let go: the line looks up where the
            // page is seen.)
            drop(copied);
            crate::synctell::checked((self.start, self.len, self.id), now, compared as u64, &missed);
        }
        bytes
    }

    /// `crate::synctell`'s reach of root views (with its counters): a
    /// window's refresh takes `runs` (from, to, known); its bytes, those above
    /// the highest byte an ask with a length named in it ([`Shadow::reach`]),
    /// and the window counted once a frame, with a reach known or not.
    fn count_reach(&self, runs: &[(usize, usize, bool)]) {
        let bytes: usize = runs.iter().map(|r| r.1.saturating_sub(r.0)).sum();
        if bytes == 0 {
            return;
        }
        let reach = self.reach.load(Ordering::Relaxed) as usize;
        let above: usize = if reach == 0 { 0 } else { runs.iter().map(|&(a, b, _)| b.saturating_sub(a.max(reach))).sum() };
        let frame = crate::frame::current() + 1;
        let first = self.reach_frame.load(Ordering::Relaxed) != frame && self.reach_frame.swap(frame, Ordering::Relaxed) != frame;
        crate::synctell::reach_counted(bytes as u64, above as u64, reach != 0, self.unsized_asks.load(Ordering::Relaxed) > 0, first);
    }

    /// With `crate::synctell`'s counters: of `again` (pages taken before and
    /// written since, in page order) and `parts` (the parts of each taken
    /// again), the pages of the runtime's table the asking found written,
    /// which it gives whole (`crate::watch::parts_written`: stamped since the
    /// copy took them): their 4 KiB parts in `[from, to)`, and of those the
    /// parts whose bytes differ from the copy's in one at least, read before
    /// the copy takes them. Nothing of what is copied changes; the reads cost
    /// time, which is why only with the counters. (The page's stamp is read
    /// again here: a stamp newer than the asking's answer counts a page the
    /// answer took whole for another reason.)
    fn count_table_parts(&self, from: usize, to: usize, again: &[(usize, u64)], parts: &[u16]) {
        const PART: usize = PAGE / 16;
        thread_local! {
            /// A part of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let start = self.start as usize;
        // (Not of a window in card memory the CPU maps: slow to read. Nor of
        // what has no copy of its own.)
        let compares = !self.mapped && self.place.is_none() && !self.gpu_only;
        let (mut taken, mut differing, mut not_compared) = (0u64, 0u64, 0u64);
        let mut mark = None;
        for (&(page, at), &whole) in again.iter().zip(parts) {
            if whole != u16::MAX || !crate::soft::stamp_of(page).is_some_and(|stamp| stamp > at) {
                continue;
            }
            for k in 0..16 {
                let (a, b) = ((page * PAGE + k * PART).max(from), (page * PAGE + (k + 1) * PART).min(to));
                if a >= b {
                    continue;
                }
                taken += 1;
                if !compares {
                    not_compared += 1;
                    continue;
                }
                // (Read as the copy reads: a guarded page this touches is the
                // echo's, `crate::landreads`.)
                mark.get_or_insert_with(|| crate::landreads::mark(crate::landreads::Who::Refresh));
                TITLE.with_borrow_mut(|title| {
                    title.resize(PART, 0);
                    let title = &mut title[..b - a];
                    // (Pages that are not there read as zeros, as the copy's.)
                    crate::host::copy_mapped(title.as_mut_ptr(), a as *const u8, b - a, false);
                    // SAFETY: inside the copy's mapping (`[from, to)` lies in
                    // the buffer); this refresh is the only one of the range.
                    let held = unsafe { std::slice::from_raw_parts(self.data.add(a - start).cast_const(), b - a) };
                    if held != &*title {
                        differing += 1;
                    }
                });
            }
        }
        drop(mark);
        if taken != 0 {
            crate::synctell::table_parts_counted(self.window, taken, differing, not_compared);
        }
    }

    /// [`Shadow::take`] of `runs` (from, to, known), on several threads if
    /// they are long: the big heap's copy has some 4 MB of them in each of
    /// 14 refreshes a frame, on one thread while the others had nothing.
    fn take_all(&self, runs: Vec<(usize, usize, bool)>) -> usize {
        const LONG: usize = 1 << 20;
        const PART: usize = 256 << 10;
        let bytes = runs.iter().map(|r| r.1 - r.0).sum();
        // `crate::cardall`: the read guards of what it keeps by the dwords
        // that changed, off once for the whole refresh, on again when it is
        // done (`VICTORY_CARD_OWNS_ALL_OPEN_ONCE`; else part by part).
        let opened = self.open_kept(&runs);
        // (A first copy ahead stays on its one kept thread: spread, it would
        // take every kept thread, and the submitting thread waiting for its
        // own jobs takes queued parts too.)
        // `VICTORY_COPY_CENSUS`: the parts' own work, on whichever thread,
        // apart from what this thread does while it waits for them.
        let timed = census() != 0 && !AHEAD_HERE.get();
        if bytes < LONG || !crate::watch::light() || AHEAD_HERE.get() {
            let once = opened.as_ref().map(|o| o.fired());
            let began = timed.then(std::time::Instant::now);
            for (from, to, known) in runs {
                self.take(from, to, known, once);
            }
            if let Some(began) = began {
                census_time(self.kind(), T_OWN, began.elapsed().as_nanos() as u64);
            }
            return bytes;
        }
        let mut parts = Vec::with_capacity(bytes / PART + runs.len());
        for (from, to, known) in runs {
            let mut at = from;
            while at < to {
                // Whole pages to a part.
                let next = ((at / PAGE) * PAGE + PART).min(to);
                parts.push((at, next, known));
                at = next;
            }
        }
        let this = std::ptr::from_ref(self) as usize;
        let once: Option<Arc<[usize]>> = opened.as_ref().map(|o| Arc::from(o.fired()));
        let (kind, spent) = (self.kind(), timed.then(wide_spent));
        wide_each(parts.len(), move |i| {
            // SAFETY: `wide_each` returns when every part is done, before
            // the borrow of `self` ends. The parts lie apart.
            let this = unsafe { &*(this as *const Shadow) };
            let (from, to, known) = parts[i];
            let began = timed.then(std::time::Instant::now);
            this.take(from, to, known, once.as_deref());
            if let Some(began) = began {
                census_time(kind, T_OWN, began.elapsed().as_nanos() as u64);
            }
        });
        if let Some(was) = spent {
            let now = wide_spent();
            census_time(kind, T_FOREIGN, now[0] - was[0]);
            census_time(kind, T_WAITED, now[1] - was[1]);
        }
        drop(opened);
        bytes
    }

    /// `crate::cardall`'s opening once ([`crate::cardall::open_once`]): the
    /// read guards of what the rule keeps of this copy by the dwords that
    /// changed ([`crate::cardall::kept_parts`]) within `runs`, taken off for
    /// the whole refresh, until what this returns ends. `None` where
    /// [`Shadow::take`] opens them part by part, or nothing of `runs` is kept
    /// so.
    fn open_kept(&self, runs: &[(usize, usize, bool)]) -> Option<crate::landreads::Opened> {
        if !crate::cardall::open_once()
            || self.card.is_none()
            || !self.card_owns.load(Ordering::Relaxed)
            || self.changes_only.load(Ordering::Relaxed)
            || send_changed()
        {
            return None;
        }
        let lo = runs.iter().map(|r| r.0).min()?;
        let hi = runs.iter().map(|r| r.1).max()?;
        let kept = crate::cardall::kept_parts(self.id, lo, hi);
        if kept.is_empty() {
            return None;
        }
        let mut asked: Vec<(usize, usize)> = runs.iter().filter(|r| r.0 < r.1).map(|r| (r.0, r.1)).collect();
        asked.sort_unstable();
        // What is kept of each run (both in order).
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut i = 0;
        for (a, b) in asked {
            while i < kept.len() && kept[i].1 <= a {
                i += 1;
            }
            let mut j = i;
            while j < kept.len() && kept[j].0 < b {
                ranges.push((kept[j].0.max(a), kept[j].1.min(b)));
                j += 1;
            }
        }
        if ranges.is_empty() {
            return None;
        }
        Some(crate::cardall::open_for_refresh_all(&ranges))
    }

    /// `crate::cardall`'s count of a refresh by the dwords that changed of
    /// `[from, to)`: its pieces of 64 KiB (as [`Shadow::take_as`] compared
    /// them, `DWORD_SEEN`), by owned now by this copy or only ever kept, and
    /// by who told them written: a fault on our read guard in the piece
    /// (`fired`, pages of 4 KiB in order: the title's CPU wrote), else a
    /// landing of ours noted there since the last such refresh, else the
    /// kernel's asking.
    fn count_pieces(&self, from: usize, to: usize, fired: &[usize]) {
        use crate::cardall::{TOLD_ASKING, TOLD_GUARD, TOLD_LANDING};
        let owned = crate::cardall::owned_parts(self.id, from, to);
        let first = self.start as usize / KERNEL_PAGE;
        let mut counts = [[0u64; 2]; 6];
        // `VICTORY_CARD_OWNS_SKIP=count`: the pieces a skip would leave
        // unread (owned now, no fault on our guard, no landing of ours since
        // the last look), and of them those that had changed all the same.
        let skip_count = crate::cardall::skip_count();
        let mut skippable = [0u64; 4];
        let mut landed = self.landed_dw.lock().unwrap_or_else(|e| e.into_inner());
        DWORD_SEEN.with_borrow_mut(|seen| {
            for &(at, same) in seen.iter() {
                let end = ((at / PAGE + 1) * PAGE).min(to);
                let mine = owned.iter().any(|&(a, b)| a < end && at < b);
                let i = fired.partition_point(|&p| p + KERNEL_PAGE <= at);
                let guard = fired.get(i).is_some_and(|&p| p < end);
                // (The landings noted in the piece are taken, whoever told.)
                let mut landing = false;
                if !landed.is_empty() {
                    for page in at / KERNEL_PAGE - first..end.div_ceil(KERNEL_PAGE) - first {
                        if let Some(word) = landed.get_mut(page / 64)
                            && *word >> (page % 64) & 1 != 0
                        {
                            *word &= !(1 << (page % 64));
                            landing = true;
                        }
                    }
                }
                let told = if guard {
                    TOLD_GUARD
                } else if landing {
                    TOLD_LANDING
                } else {
                    TOLD_ASKING
                };
                let k = if mine { 0 } else { 3 } + told;
                counts[k][0] += 1;
                counts[k][1] += u64::from(same);
                if skip_count && mine && told == TOLD_ASKING {
                    let bytes = end.saturating_sub(at) as u64;
                    skippable[0] += 1;
                    skippable[1] += bytes;
                    if !same {
                        skippable[2] += 1;
                        skippable[3] += bytes;
                    }
                }
            }
            seen.clear();
        });
        drop(landed);
        crate::cardall::pieces_taken(&counts);
        if skip_count {
            crate::cardall::skippable(&skippable);
        }
    }

    /// What shaders wrote in `[from, to)` (offsets) was put into title memory.
    fn note_landing(&self, from: usize, to: usize) {
        let first = self.start as usize / KERNEL_PAGE;
        let pages = (self.start as usize + from) / KERNEL_PAGE - first..(self.start as usize + to).div_ceil(KERNEL_PAGE) - first;
        let mut bits = self.landings.lock().unwrap_or_else(|e| e.into_inner());
        if bits.is_empty() {
            let all = (self.start + self.len).div_ceil(KERNEL_PAGE as u64) as usize - first;
            bits.resize(all.div_ceil(64), 0);
        }
        for page in pages.clone() {
            bits[page / 64] |= 1 << (page % 64);
        }
        self.landing.store(true, Ordering::Release);
        drop(bits);
        if self.card_owns.load(Ordering::Relaxed) {
            let mut bits = self.landed_dw.lock().unwrap_or_else(|e| e.into_inner());
            if bits.is_empty() {
                let all = (self.start + self.len).div_ceil(KERNEL_PAGE as u64) as usize - first;
                bits.resize(all.div_ceil(64), 0);
            }
            for page in pages {
                bits[page / 64] |= 1 << (page % 64);
            }
        }
    }

    /// [`Shadow::take`] of `[from, to)`, which the copy held before and which
    /// is written since: where it may be only the landing that wrote it, the
    /// 4 KiB that title memory and the CPU's side have alike are left as they
    /// are, and nothing of them is sent ([`land_echo`]).
    fn take_landed(&self, from: usize, to: usize) -> usize {
        self.take_landed_with(from, to, land_echo_in_place())
    }

    /// [`echo_quiet`]: the title was seen writing the copy now.
    fn title_wrote(&self) {
        if echo_quiet() != 0 {
            let now = crate::frame::current();
            if self.title_seen.load(Ordering::Relaxed) != now {
                self.title_seen.store(now, Ordering::Relaxed);
            }
        }
    }

    /// [`echo_quiet`]: what the refresh about to take its runs does with
    /// landed pages (`echo_now`); before a refresh that compares, the pages
    /// owed are compared. Called with the copy's lock held (one refresh of
    /// it at a time).
    fn echo_decide(&self) {
        let mode = echo_quiet();
        if mode == 0 || self.card.is_none() || !self.landing.load(Ordering::Acquire) {
            return;
        }
        let since = crate::frame::current().saturating_sub(self.title_seen.load(Ordering::Relaxed));
        let quiet = since >= echo_quiet_frames();
        let n = if quiet && mode == QUIET_SKIP { self.echo_quiet_n.fetch_add(1, Ordering::Relaxed) } else { 0 };
        let choice = echo_choice(mode, since, echo_quiet_frames(), n, echo_quiet_check());
        if quiet {
            ECHO_QUIET[6].fetch_add(1, Ordering::Relaxed);
        }
        if choice != ECHO_SKIP {
            let owed = std::mem::take(&mut *self.echo_owed.lock().unwrap_or_else(|e| e.into_inner()));
            if !owed.is_empty() {
                let in_place = land_echo_in_place();
                let mut title = Vec::new();
                let _mark = crate::landreads::mark(crate::landreads::Who::Refresh);
                for (a, b) in owed {
                    let new = self.echo_run(a, b, in_place, &mut title);
                    ECHO_QUIET[4].fetch_add((b - a) as u64, Ordering::Relaxed);
                    ECHO_QUIET[5].fetch_add(new, Ordering::Relaxed);
                }
            }
        }
        self.echo_now.store(choice, Ordering::Relaxed);
    }

    /// The landed pages of `[from, to)` compared with the copy, those with a
    /// byte of the title's taken ([`Shadow::take_landed`]). Returns the
    /// bytes of those.
    fn echo_run(&self, from: usize, to: usize, in_place: bool, title: &mut Vec<u8>) -> u64 {
        let start = self.start as usize;
        let mut new_bytes = 0;
        if in_place {
            let mut at = from;
            while at < to {
                let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                if self.echo_in_place(at, next, title) {
                    new_bytes += (next - at) as u64;
                }
                at = next;
            }
            return new_bytes;
        }
        title.resize(to - from, 0);
        // (Pages that are not there read as zeros.)
        crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, to - from, false);
        let mut at = from;
        while at < to {
            let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
            let title = &title[at - from..next - from];
            // SAFETY: inside the mapping of the copy's CPU side, which
            // nothing else reads or writes there: no shader's range
            // holds it, and the parts of a refresh lie apart.
            let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), next - at) };
            let new = title != held;
            if new {
                held.copy_from_slice(title);
                new_bytes += (next - at) as u64;
            }
            self.echo_seen(at, next, new);
            at = next;
        }
        new_bytes
    }

    /// [`Shadow::take_landed`], compared in place or not.
    fn take_landed_with(&self, from: usize, to: usize, in_place: bool) -> usize {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let start = self.start as usize;
        let first = start / KERNEL_PAGE;
        // Runs of pages noted, and not noted (any more).
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        {
            let mut bits = self.landings.lock().unwrap_or_else(|e| e.into_inner());
            let mut at = from;
            while at < to {
                let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                let page = at / KERNEL_PAGE - first;
                let noted = bits.get(page / 64).is_some_and(|word| word >> (page % 64) & 1 != 0);
                // (A page looked at in part is looked at again.)
                if noted && next - at == KERNEL_PAGE {
                    bits[page / 64] &= !(1 << (page % 64));
                }
                match runs.last_mut() {
                    Some(last) if last.2 == noted && next - last.0 <= PAGE => last.1 = next,
                    _ => runs.push((at, next, noted)),
                }
                at = next;
            }
        }
        // `VICTORY_ECHO_QUIET`: a page no landing was noted in is the title's.
        if echo_quiet() != 0 && runs.iter().any(|r| !r.2) {
            self.title_wrote();
        }
        let choice = self.echo_now.load(Ordering::Relaxed);
        let timed = choice != ECHO_COMPARE || census() != 0;
        TITLE.with_borrow_mut(|title| {
            for (from, to, noted) in runs {
                if !noted {
                    self.copy(from, to);
                    continue;
                }
                // A quiet copy's landed pages, left owed (not read): compared
                // at the next refresh of it that compares.
                if choice == ECHO_SKIP {
                    let mut owed = self.echo_owed.lock().unwrap_or_else(|e| e.into_inner());
                    match owed.last_mut() {
                        Some(last) if last.1 == from => last.1 = to,
                        _ => owed.push((from, to)),
                    }
                    drop(owed);
                    ECHO_QUIET[3].fetch_add((to - from) as u64, Ordering::Relaxed);
                    continue;
                }
                let began = timed.then(std::time::Instant::now);
                let new = self.echo_run(from, to, in_place, title);
                if let Some(began) = began {
                    let ns = began.elapsed().as_nanos() as u64;
                    if census() != 0 {
                        CENSUS_ECHO[0].fetch_add((to - from) as u64, Ordering::Relaxed);
                        CENSUS_ECHO[1].fetch_add(ns, Ordering::Relaxed);
                    }
                    if choice != ECHO_COMPARE {
                        ECHO_QUIET[0].fetch_add((to - from) as u64, Ordering::Relaxed);
                        ECHO_QUIET[1].fetch_add(new, Ordering::Relaxed);
                        ECHO_QUIET[2].fetch_add(ns, Ordering::Relaxed);
                    }
                }
            }
        });
        to - from
    }

    /// [`Shadow::take_landed`] of `[at, next)`, within one 4 KiB page, in
    /// one pass over title memory and the CPU's side ([`land_echo_in_place`]).
    /// A page that is not there, or a length that is not whole records of 32
    /// bytes, is read into `title` first, as before (absent pages as zeros).
    /// Whether the page had a byte of the title's.
    fn echo_in_place(&self, at: usize, next: usize, title: &mut Vec<u8>) -> bool {
        let n = next - at;
        // SAFETY: inside the mapping of the copy's CPU side, which nothing
        // else reads or writes there: no shader's range holds it, and the
        // parts of a refresh lie apart.
        let held = unsafe { self.data.add(at - self.start as usize) };
        let mut new = false;
        if n.is_multiple_of(32) {
            let mut bits = [0u64; KERNEL_PAGE / 32 / 64];
            // SAFETY: `held` is the copy's, `n` bytes (above); `bits` has a
            // bit for each record, all 0; title memory as `copy`'s source;
            // `on` was asked ([`land_echo_in_place`]).
            let there = unsafe { crate::safecopy::changed(at as *const u8, held, n / 32, &mut bits) };
            new = bits.iter().any(|&b| b != 0);
            if there {
                ECHO_IN_PLACE.fetch_add(n as u64, Ordering::Relaxed);
                self.echo_seen(at, next, new);
                return new;
            }
        }
        title.resize(n, 0);
        // (Pages that are not there read as zeros.)
        crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
        // SAFETY: as above.
        let held = unsafe { std::slice::from_raw_parts_mut(held, n) };
        if title[..] != held[..] {
            held.copy_from_slice(title);
            new = true;
        }
        self.echo_seen(at, next, new);
        new
    }

    /// `[at, next)` of a page a landing was noted in was looked at: the
    /// copy held it already, or (`new`) it took the title's bytes, which go
    /// up.
    fn echo_seen(&self, at: usize, next: usize, new: bool) {
        crate::landreads::echo(self, (next - at) as u64);
        let start = self.start as usize;
        if new {
            ECHO[1].fetch_add((next - at) as u64, Ordering::Relaxed);
            self.changed(at - start, next - start);
            self.card_changed(at - start, next - start);
            // (`VICTORY_ECHO_QUIET`: the title wrote here.)
            self.title_wrote();
        } else {
            ECHO[0].fetch_add((next - at) as u64, Ordering::Relaxed);
        }
    }

    /// Copies title memory `[from, to)` (inside the buffer) into the copy;
    /// `known`: the copy held it before ([`send_changed`]). `once`: the read
    /// guards of what `crate::cardall` keeps by the dwords that changed are
    /// off for the whole refresh already ([`Shadow::open_kept`]), and these
    /// pages of it had a guard's fault since they were last guarded.
    fn take(&self, from: usize, to: usize, known: bool, once: Option<&[usize]>) -> usize {
        let changes = self.changes_only.load(Ordering::Relaxed) || send_changed();
        // `crate::cardall` (off by default): of a copy some of whose memory
        // the general rule leaves to the card, that memory (and what it ever
        // left there) takes only the dwords the title changed; the rest is
        // taken as any copy's.
        if !changes && self.card.is_some() && self.card_owns.load(Ordering::Relaxed) {
            let parts = crate::cardall::kept_parts(self.id, from, to);
            if !parts.is_empty() {
                let mut here = from;
                for (a, b) in parts {
                    if here < a {
                        self.take_as(here, a, known, false);
                    }
                    let began = std::time::Instant::now();
                    // (Its read guards off a stretch at a time, not a fault
                    // a page, and on again after: `VICTORY_CARD_OWNS_ALL_OPEN`;
                    // with `once`, opened for all of the refresh before.)
                    let mut opened = if once.is_none() { crate::cardall::open_for_refresh(a, b) } else { None };
                    DWORD_PAGES.set((0, 0));
                    DWORD_SEEN.with_borrow_mut(Vec::clear);
                    DWORD_RECORD.set(true);
                    self.take_as(a, b, known, true);
                    DWORD_RECORD.set(false);
                    let fired = match (once, opened.as_mut()) {
                        (Some(_), _) => Vec::new(),
                        (None, Some(opened)) => opened.take_fired(),
                        (None, None) => crate::landreads::fired_in(a, b),
                    };
                    drop(opened);
                    let (pages, same) = DWORD_PAGES.take();
                    self.count_pieces(a, b, once.unwrap_or(&fired[..]));
                    crate::cardall::refreshed(self.id, self.span(), a, b, pages, same, began);
                    here = b;
                }
                if here < to {
                    self.take_as(here, to, known, false);
                }
                return to - from;
            }
        }
        self.take_as(from, to, known, changes)
    }

    /// [`Shadow::take`], by the dwords that changed or not (`changes`).
    fn take_as(&self, from: usize, to: usize, known: bool, changes: bool) -> usize {
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        // (With `crate::landreads`: a guarded page this reads is the echo's,
        // and is guarded again after it.)
        let _mark = crate::landreads::mark(crate::landreads::Who::Refresh);
        let Some(card) = self.card.as_ref().filter(|_| changes) else {
            if known && self.card.is_some() && self.landing.load(Ordering::Acquire) && land_echo() && !crate::host::upcheck::on() {
                return self.take_landed(from, to);
            }
            return self.copy(from, to);
        };
        // (A copy keeping shaders' writes on the card for `crate::cardowns`:
        // a page sent up whole would go over them; the CPU's side and the
        // card's began alike, so the dwords that differ are what is new.)
        let whole = !known && !self.card_owns.load(Ordering::Relaxed) && card.before.lock().unwrap_or_else(|e| e.into_inner()).is_none();
        let start = self.start as usize;
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let mut at = from;
            while at < to {
                let n = (PAGE - at % PAGE).min(to - at);
                let title = &mut title[..n];
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
                // SAFETY: inside the mapping of the copy's CPU side, which
                // nothing else reads or writes there (the card copies from
                // it): no shader's range holds it, and the parts of a
                // refresh lie apart.
                let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), n) };
                let was = crate::host::upcheck::on().then(|| held.to_vec());
                let runs = if whole { vec![(0, n)] } else { dword_runs(at, held, title, 0) };
                for &(a, len) in &runs {
                    held[a..a + len].copy_from_slice(&title[a..a + len]);
                    self.changed(at - start + a, at - start + a + len);
                }
                self.card_changed_runs(runs.iter().map(|&(a, len)| (at - start + a, at - start + a + len)));
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at - start, &was, held);
                }
                SEND[0].fetch_add(n as u64, Ordering::Relaxed);
                if runs.is_empty() {
                    SEND[1].fetch_add(n as u64, Ordering::Relaxed);
                }
                DWORD_PAGES.set({
                    let (pages, same) = DWORD_PAGES.get();
                    (pages + 1, same + u64::from(runs.is_empty()))
                });
                if DWORD_RECORD.get() {
                    DWORD_SEEN.with_borrow_mut(|seen| seen.push((at, runs.is_empty())));
                }
                SEND[2].fetch_add(runs.iter().map(|r| r.1 as u64).sum(), Ordering::Relaxed);
                SEND[3].fetch_add(runs.len() as u64, Ordering::Relaxed);
                at += n;
            }
        });
        to - from
    }

    /// Copies title memory `[from, to)`, cut to the buffer, into the copy.
    fn copy(&self, from: usize, to: usize) -> usize {
        let _mark = crate::landreads::mark(crate::landreads::Who::Refresh);
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        // SAFETY: inside the mapping (`from` and `to` are within the buffer).
        let at = unsafe { self.data.add(from - start) };
        // `VICTORY_TABLE_COMPARE=1`: a window's take of the runtime's table's
        // pages writes only the parts that differ (not of a window in card
        // memory the CPU maps: slow to read; nor of what has no copy of its
        // own).
        if self.window
            && self.card.is_none()
            && from < to
            && table_compare()
            && !self.mapped
            && self.place.is_none()
            && !self.gpu_only
            && crate::soft::any(from, to)
        {
            self.copy_compared(from, to);
            return to - from;
        }
        if self.card.is_some() && from < to && crate::host::upcheck::on() {
            for_pieces_of(from - start, to - start, |a, b| {
                let was = self.card_held(a, b - a);
                // SAFETY: inside the mapping, as above.
                crate::host::copy_mapped(unsafe { self.data.add(a) }, (start + a) as *const u8, b - a, false);
                crate::host::upcheck::note(self.id, a, &was, &self.card_held(a, b - a));
            });
        } else {
            crate::host::copy_mapped(at, from as *const u8, to - from, false);
        }
        // After the bytes are in: a snapshot taken meanwhile is not current.
        self.changed(from - start, to - start);
        self.card_changed(from - start, to - start);
        to - from
    }

    /// [`Shadow::copy`] of a window, `[from, to)` inside the buffer, with
    /// [`table_compare`]: the title's bytes a 64 KiB page at a time into a
    /// buffer of this thread's, and of them into the copy only the 4 KiB
    /// parts that differ from what it holds.
    fn copy_compared(&self, from: usize, to: usize) {
        const PART: usize = PAGE / 16;
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let began = std::time::Instant::now();
        let start = self.start as usize;
        let mut written = 0usize;
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let mut at = from;
            while at < to {
                let n = (PAGE - at % PAGE).min(to - at);
                let title = &mut title[..n];
                // (Pages that are not there read as zeros, as the plain take's.)
                crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
                // SAFETY: inside the copy's mapping (`[from, to)` lies in the
                // buffer); no shader writes it (`update_free`) and this
                // refresh is the only one of the range.
                let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), n) };
                for (a, b) in differing_runs(title, held, PART) {
                    held[a..b].copy_from_slice(&title[a..b]);
                    // After the bytes are in, as the plain take.
                    self.changed(at - start + a, at - start + b);
                    written += b - a;
                }
                at += n;
            }
        });
        TABLE_COMPARED[0].fetch_add(1, Ordering::Relaxed);
        TABLE_COMPARED[1].fetch_add((to - from) as u64, Ordering::Relaxed);
        TABLE_COMPARED[2].fetch_add(written as u64, Ordering::Relaxed);
        TABLE_COMPARED[3].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Whether shaders read and write this copy in the card's own memory
    /// ([`cards`]).
    pub(crate) fn carded(&self) -> bool {
        self.card.is_some()
    }

    /// Shaders store in it what is not declared: from here on only the dwords
    /// the title changes go up ([`by_address`]).
    pub(crate) fn keep_stores(&self) {
        self.changes_only.store(true, Ordering::Relaxed);
    }

    /// Offsets `[from, to)` go up again whole, as the CPU's side has them.
    pub(crate) fn resend(&self, from: usize, to: usize) {
        self.card_changed(from, to);
    }

    /// Of an arena with no staging buffer ([`arena_staging`]): what stands
    /// for that buffer.
    fn own_side(&self) -> Option<&OwnSide> {
        self.card.as_ref()?.own.as_ref()
    }

    /// Whether it is an arena with no staging buffer, its CPU side the arena
    /// itself ([`arena_staging`]).
    pub(crate) fn own_sided(&self) -> bool {
        self.own_side().is_some()
    }

    /// `crate::memory` is about to write offsets `[offset, offset + len)` of
    /// an arena with no staging buffer (under its lock, the arena's only
    /// writer): the pages a refresh took keep their bytes as they are now,
    /// what the staging buffer would hold, until the next refresh. Hold what
    /// comes back while writing. `None` (nothing to hold) for any other copy.
    pub(crate) fn arena_write(&self, offset: usize, len: usize) -> Option<ArenaWrite<'_>> {
        let own = self.own_side()?;
        let mut pages = own.0.lock().unwrap_or_else(|e| e.into_inner());
        let end = (offset + len).min(self.len as usize);
        for page in offset / PAGE..end.div_ceil(PAGE) {
            if pages.taken.get(page).copied().unwrap_or(false) && !pages.saved.contains_key(&page) {
                let n = PAGE.min(self.len as usize - page * PAGE);
                // SAFETY: inside the arena (`data`, `len` bytes), which only
                // `crate::memory` writes, and not while this lock is held.
                let bytes = unsafe { std::slice::from_raw_parts(self.data.add(page * PAGE).cast_const(), n) };
                pages.saved.insert(page, bytes.into());
            }
        }
        Some(ArenaWrite { _held: pages })
    }

    /// The refresh of an arena with no staging buffer, offsets `[from, to)`:
    /// as the staging buffer's refresh took it. A page no refresh took yet
    /// goes up whole (all pages with `whole`, as a copy of the range into the
    /// staging buffer sent them); of the others the dwords that differ from
    /// the page's bytes of the last refresh. The pages are as the refresh
    /// left them from then on. Returns the bytes that go up.
    fn own_refresh(&self, own: &OwnSide, from: usize, to: usize, whole: bool) -> usize {
        let mut pages = own.0.lock().unwrap_or_else(|e| e.into_inner());
        let pages = &mut *pages;
        if !whole && pages.saved.is_empty() && pages.taken_count == pages.taken.len() {
            return 0;
        }
        let len = self.len as usize;
        let to = to.min(len);
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for page in from / PAGE..to.div_ceil(PAGE) {
            let (first, last) = (page * PAGE, ((page + 1) * PAGE).min(len));
            let (lo, hi) = (from.max(first), to.min(last));
            if lo >= hi {
                continue;
            }
            let all = lo == first && hi == last;
            // SAFETY: inside the arena, which nothing writes while the lock
            // is held (`arena_write`).
            let arena = unsafe { std::slice::from_raw_parts(self.data.add(lo).cast_const(), hi - lo) };
            let fresh = !pages.taken[page];
            if whole || fresh {
                runs.push((lo, hi));
                if all {
                    if fresh {
                        pages.taken[page] = true;
                        pages.taken_count += 1;
                    }
                    pages.saved.remove(&page);
                } else if fresh {
                    // A part of a page none took whole: the rest stays zeros.
                    let held = pages.saved.entry(page).or_insert_with(|| vec![0; last - first].into());
                    held[lo - first..hi - first].copy_from_slice(arena);
                } else if let Some(held) = pages.saved.get_mut(&page) {
                    // A part of a page that changed since: the part is the
                    // arena's now.
                    held[lo - first..hi - first].copy_from_slice(arena);
                    // SAFETY: inside the arena, as above.
                    if held[..] == *unsafe { std::slice::from_raw_parts(self.data.add(first).cast_const(), last - first) } {
                        pages.saved.remove(&page);
                    }
                }
                continue;
            }
            let Some(held) = pages.saved.get_mut(&page) else {
                continue;
            };
            let held_part = &mut held[lo - first..hi - first];
            for (a, n) in dword_runs(self.start as usize + lo, arena, &*held_part, 0) {
                held_part[a..a + n].copy_from_slice(&arena[a..a + n]);
                runs.push((lo + a, lo + a + n));
            }
            // SAFETY: inside the arena, as above.
            if all || held[..] == *unsafe { std::slice::from_raw_parts(self.data.add(first).cast_const(), last - first) } {
                pages.saved.remove(&page);
            }
        }
        let bytes = runs.iter().map(|r| r.1 - r.0).sum();
        self.card_changed_runs(runs.into_iter());
        bytes
    }

    /// Of an arena with no staging buffer: `runs` (offset in the arena,
    /// offset from `to`, bytes) of what the staging buffer would hold, into
    /// memory at `to`, and the dwords of `words` (offset ranges of whole
    /// words) to pairs of offset and value at `pairs`. Under the arena's lock: `crate::memory`
    /// writes nothing meanwhile.
    ///
    /// # Safety
    /// `to` and `pairs` have room for them; the runs lie in the arena.
    pub(crate) unsafe fn arena_send(&self, runs: &[(usize, usize, usize)], to: usize, words: &[(usize, usize)], pairs: usize) {
        let Some(own) = self.own_side() else {
            return;
        };
        let pages = own.0.lock().unwrap_or_else(|e| e.into_inner());
        // Where the byte at offset `at` is read from, and how many from there
        // lie in its page: the page kept, the arena, or zeros.
        let source = |at: usize| -> (Option<*const u8>, usize) {
            let page = at / PAGE;
            let n = (page + 1) * PAGE - at;
            match pages.saved.get(&page) {
                Some(held) => (Some(held[at - page * PAGE..].as_ptr()), n),
                // SAFETY: inside the arena.
                None if pages.taken[page] => (Some(unsafe { self.data.add(at).cast_const() }), n),
                None => (None, n),
            }
        };
        // (On this thread, not `copy_all`'s: a refresh on those threads may
        // be waiting for the lock held here.)
        for &(at, offset, n) in runs {
            let mut done = 0;
            while done < n {
                let (from, there) = source(at + done);
                let m = there.min(n - done);
                let dst = (to + offset + done) as *mut u8;
                match from {
                    // SAFETY: the caller's room; `m` bytes of the page from
                    // `from`.
                    Some(from) => unsafe { std::ptr::copy_nonoverlapping(from, dst, m) },
                    // SAFETY: the caller's room.
                    None => unsafe { std::ptr::write_bytes(dst, 0, m) },
                }
                done += m;
            }
        }
        let mut out = pairs as *mut [u32; 2];
        for &(a, b) in words {
            for at in (a..b).step_by(4) {
                let word = match source(at).0 {
                    // SAFETY: a word in the page (runs of whole words).
                    Some(from) => unsafe { from.cast::<u32>().read_unaligned() },
                    None => 0,
                };
                // SAFETY: the caller's room.
                unsafe {
                    out.write([at as u32, word]);
                    out = out.add(1);
                }
            }
        }
    }

    /// The CPU side's bytes at offsets `[from, to)` changed: they go to the
    /// card's side before the next submission.
    fn card_changed(&self, from: usize, to: usize) {
        self.card_changed_runs(std::iter::once((from, to)));
    }

    /// [`Shadow::card_changed`] of each of `runs`.
    fn card_changed_runs(&self, runs: impl Iterator<Item = (usize, usize)>) {
        let Some(card) = &self.card else {
            return;
        };
        let most = runs.size_hint().0;
        let mut runs = runs.filter(|r| r.0 < r.1).peekable();
        if runs.peek().is_none() {
            return;
        }
        let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
        dirty.reserve(most);
        for (from, to) in runs {
            match dirty.last_mut() {
                Some(last) if from <= last.1 && to >= last.0 => *last = (last.0.min(from), last.1.max(to)),
                _ => dirty.push((from, to)),
            }
        }
        // (Under the lock: what takes the list sees it or finds it set.)
        card.touched.store(true, Ordering::Release);
    }

    /// Whether shaders were ever declared to write it.
    pub(crate) fn written(&self) -> bool {
        self.written.load(Ordering::Relaxed)
    }

    /// `bytes` were put into title memory at `address`, and the submission
    /// being prepared copies the same to the copy at that copy's place in its
    /// list: the reference (the CPU's side of a copy in the card's memory, the
    /// snapshot) takes them and nothing is sent. What the card makes of them
    /// is then what differs from them when the submission has run. The range
    /// is declared written by it, and its sends are taken.
    pub(crate) fn placed_copy(&self, address: usize, bytes: &[u8]) {
        let (from, to) = self.inside(address, bytes.len());
        // (Nor an arena that is its own CPU side: its bytes are the title
        // memory it stands for, and the title copies nothing into it.)
        if from >= to || self.place.is_some() || self.gpu_only || self.own_sided() {
            return;
        }
        let bytes = &bytes[self.start as usize + from - address..][..to - from];
        // (No first copy ahead writes the copy under these bytes.)
        let _users = self.enter();
        let _merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
        if self.card.is_some() {
            // SAFETY: inside the mapping of the CPU's side, in a range no
            // refresh writes; the lock keeps the landing out.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.add(from), bytes.len()) };
        } else if let Some(snapshot) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            // SAFETY: the snapshot's allocation holds the copy's length.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), snapshot.as_mut_ptr().add(from), bytes.len()) };
        }
        self.changed(from, to);
    }

    /// Whether [`Shadow::forward_into`] puts bytes into it: a copy in the
    /// PC's memory, which the card reads as the CPU leaves it (not one at its
    /// place, of memory only the card uses, nor an arena that is its own CPU
    /// side).
    pub(crate) fn takes_forwards(&self) -> bool {
        self.card.is_none() && self.place.is_none() && !self.gpu_only && !self.own_sided() && !self.data.is_null()
    }

    /// A copy at its place in a flight put `bytes` at title address
    /// `address`, where title memory held `old` when it was prepared and holds
    /// it until the flight lands (`crate::host`'s forward,
    /// `VICTORY_PLACED_FORWARD`): of the bytes this copy holds, those that
    /// differ from `old` take the copy's, as title memory will. After the
    /// refreshes of the submission that reads them, before it goes to the
    /// card. How many bytes were put, and how many it held already; `None`
    /// where it takes none ([`Shadow::takes_forwards`]) or shaders of a
    /// flight may be writing there.
    pub(crate) fn forward_into(&self, address: usize, bytes: &[u8], old: &[u8]) -> Option<(usize, usize)> {
        if !self.takes_forwards() || bytes.len() != old.len() {
            return None;
        }
        let (from, to) = self.inside(address, bytes.len());
        if from >= to {
            return Some((0, 0));
        }
        let (start, end) = (self.start as usize + from, self.start as usize + to);
        if self.writes_pending_in(start, end) {
            return None;
        }
        let at = start - address;
        let (bytes, old) = (&bytes[at..][..to - from], &old[at..][..to - from]);
        // (No first copy ahead writes the copy under these bytes.)
        let _users = self.enter();
        // As a refresh and a copy at its place take it: the landing does not
        // look at the copy halfway.
        let _merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
        // SAFETY: offsets inside the copy's CPU side, which the card reads in
        // place; the lock keeps the landing out, and the submitting thread,
        // the only one that refreshes it, is the caller.
        let here = unsafe { std::slice::from_raw_parts_mut(self.data.add(from), to - from) };
        let (put, same) = overlay(here, bytes, old);
        if put > 0 {
            self.changed(from, to);
        }
        Some((put, same))
    }

    /// Of a copy in the card's memory: where its CPU side is.
    pub(crate) fn card_data(&self) -> *const u8 {
        self.data
    }

    /// Diagnostics (`crate::watchdraw`): the CPU side of a copy the title's
    /// memory is brought into (not one in place, nor of memory only the GPU
    /// uses), and the title range it stands for (start, bytes).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn watch_view(&self) -> Option<(*const u8, u64, u64)> {
        (self.place.is_none() && !self.gpu_only && !self.data.is_null()).then_some((self.data.cast_const(), self.start, self.len))
    }

    /// Diagnostics (`crate::watchdraw`): title memory from `from` on, as
    /// just read into `title`, against the copy's CPU side, also where
    /// shaders of flights not landed yet may be writing. There a byte the
    /// card changed since the snapshot (a copy in the PC's memory, which
    /// the card writes in place) is the card's and left out; any other byte
    /// unlike title memory is one of the title's that did not reach what
    /// the card reads. A copy in the card's memory: its CPU side holds no
    /// shader writes until they land (into title memory too), so all of it
    /// is compared. `None` for a copy that is no watched view
    /// ([`Shadow::watch_view`]) or a range outside it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn unlike_beside_shader_writes(&self, from: usize, title: &[u8]) -> Option<Unlike> {
        let (data, start, len) = self.watch_view()?;
        let (start, end) = (start as usize, (start + len) as usize);
        if from < start || from + title.len() > end || title.is_empty() {
            return None;
        }
        let at = from - start;
        let busy: Vec<(usize, usize)> = if self.card.is_some() || !self.pending_any.load(Ordering::Acquire) {
            Vec::new()
        } else {
            let to = from + title.len();
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|&&(a, e)| a < to && e > from)
                .map(|&(a, e)| (a.max(from) - from, e.min(to) - from))
                .collect()
        };
        // As `merge_under_writes` holds them while it puts the title's bytes
        // into the copy and the snapshot: never seen half done.
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        let before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        // The snapshot's bytes of the declared ranges, the only ones it sets
        // (`Shadow::writing`, `take_snapshots`): none without a snapshot.
        let snapshot = before.as_ref().filter(|s| s.capacity() >= len as usize).map(|s| s.as_ptr());
        let held: Vec<(usize, usize, &[u8])> = busy
            .iter()
            .filter_map(|&(a, e)| {
                // SAFETY: the snapshot has room for the copy's length and
                // holds the bytes of every declared range at the copy's
                // offsets; its lock is held.
                snapshot.map(|s| (a, e, unsafe { std::slice::from_raw_parts(s.add(at + a), e - a) }))
            })
            .collect();
        // SAFETY: inside the copy's CPU side (checked above); a flight's
        // shaders may write it meanwhile (a copy in the PC's memory), and
        // each byte read is one it held at some moment.
        let copy = unsafe { std::slice::from_raw_parts(data.add(at), title.len()) };
        Some(unlike_beside(title, copy, &busy, &held))
    }

    /// Diagnostics: of a copy in the card's memory, what its CPU side holds
    /// at offsets `[at, at + len)` (cut to the copy).
    pub(crate) fn card_held(&self, at: usize, len: usize) -> Vec<u8> {
        let to = (at + len).min(self.len as usize);
        if self.card.is_none() || at >= to {
            return Vec::new();
        }
        // SAFETY: inside the mapping; the caller holds the submission lock,
        // under which it is written but for what is being landed.
        unsafe { std::slice::from_raw_parts(self.data.add(at).cast_const(), to - at) }.to_vec()
    }

    /// Diagnostics: the offsets whose bytes have not gone to the card's side
    /// yet.
    pub(crate) fn card_dirty_now(&self) -> Vec<(usize, usize)> {
        self.card.as_ref().map_or_else(Vec::new, |c| c.dirty.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Byte offset inside `self.buffer` where this copy's card memory starts
    /// (0 for standalone buffers; non-zero for chunks of a reserved BVH arena).
    pub(crate) fn card_offset(&self) -> u64 {
        self.card.as_ref().map_or(0, |c| c.offset)
    }

    /// Of a copy in the card's memory: the CPU's side (PC memory) as a
    /// buffer the card can read (None when it is plain memory,
    /// [`card_side_plain`]: no command may read it), the card side's bytes
    /// from before if made yet, and their size. None for an arena with no
    /// staging buffer ([`arena_staging`]): no command reads its CPU side,
    /// and it has no "before" (no shader write is declared in an arena).
    pub(crate) fn card_sides(&self) -> Option<(Option<&ID3D12Resource>, Option<ID3D12Resource>, u64)> {
        let card = self.card.as_ref()?;
        if card.staging.is_none() && card.plain.is_none() {
            return None;
        }
        let before = card.before.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Some((card.staging.as_ref(), before, card.size))
    }

    /// Whether its CPU side is plain memory ([`card_side_plain`]): its
    /// ranges cannot be copied from it by a command list.
    pub(crate) fn plain_sided(&self) -> bool {
        self.card.as_ref().is_some_and(|c| c.plain.is_some())
    }

    /// Shader writes are declared for a copy in the card's memory: makes
    /// its "before" twin with `make` (bytes to buffer) if it has none.
    /// Whether one was made now: the caller fills it, whole, from the
    /// card's side before the submission's lists run. Without one (no
    /// memory) every piece of a declared range is fetched.
    pub(crate) fn card_make_before(&self, make: impl FnOnce(u64) -> Option<ID3D12Resource>) -> bool {
        let Some(card) = &self.card else {
            return false;
        };
        let mut before = card.before.lock().unwrap_or_else(|e| e.into_inner());
        if before.is_some() {
            return false;
        }
        *before = make(card.size);
        if before.is_some() {
            CARD_BYTES[1].fetch_add(card_hash_bytes(card.size), Ordering::Relaxed);
        }
        before.is_some()
    }

    /// The declared range `[address, end)` as the compare on the card
    /// takes it; `None` if none of it lies in the copy.
    pub(crate) fn card_span(&self, address: usize, end: usize) -> Option<CardSpan> {
        let (from, to) = self.inside(address, end.saturating_sub(address));
        (from < to).then(|| card_span_of(self.start as usize, from, to))
    }

    /// The pieces that hold offsets `[from, to)` of the copy (cut to it),
    /// as the card's hashing takes them.
    pub(crate) fn card_run(&self, from: usize, to: usize) -> CardSpan {
        let to = to.min(self.len as usize);
        card_span_of(self.start as usize, from.min(to.saturating_sub(1)), to)
    }

    /// The offsets of piece `i` of `span` that lie in the span.
    pub(crate) fn card_piece(&self, span: &CardSpan, i: u32) -> (usize, usize) {
        card_piece_of(self.start as usize, self.len as usize, span, i)
    }

    /// The piece that holds offset `at`.
    pub(crate) fn card_piece_of(&self, at: usize) -> u32 {
        self.pieces(at, at + 1).start as u32
    }

    /// The offsets the compare on the card hashes of a piece: what lies of
    /// it in the card's buffer (which may be longer than the copy), widened
    /// to 16 bytes.
    pub(crate) fn card_hashed(&self, piece: u32) -> (usize, usize) {
        let size = self.card_hash_size() as usize;
        card_hashed_of(self.start as usize, size, piece as usize)
    }

    /// The bytes of the copy the card's hashes cover: the title buffer's own,
    /// rounded up to the hash's 16-byte step. The card's buffer is the title
    /// buffer rounded up to 64 KiB, of which a title buffer of 288 bytes can
    /// give nothing back but those (after fxceless c36971b2).
    /// `VICTORY_CARD_HASH_LEN=0`: the whole buffer.
    pub(crate) fn card_hash_size(&self) -> u64 {
        static OWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let size = self.card.as_ref().map_or(self.len, |c| c.size);
        if *OWN.get_or_init(|| std::env::var_os("VICTORY_CARD_HASH_LEN").is_none_or(|v| v != "0")) {
            self.len.next_multiple_of(16).min(size)
        } else {
            size
        }
    }

    /// The walls trace (`crate::host::walls_trace`): a piece of `fetched`
    /// bytes of this copy came back from the card and `written` of them
    /// went into title memory. Summed per buffer and logged once a frame:
    /// which shader-written buffers the title's CPU could see fresh in
    /// that frame, and how much of each changed.
    pub(crate) fn walls_merged(&self, fetched: usize, written: usize) {
        if !crate::host::walls_trace() {
            return;
        }
        static SEEN: Mutex<(u64, BTreeMap<u64, (u64, u32, u64, u64)>)> = Mutex::new((0, BTreeMap::new()));
        let frame = crate::frame::current();
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.0 != frame {
            let buffers: Vec<String> = seen
                .1
                .iter()
                .map(|(at, v)| format!("{at:#x}+{:#x}: {} pieces, {} fetched, {} written", v.0, v.1, v.2, v.3))
                .take(32)
                .collect();
            if !buffers.is_empty() {
                tracing::info!(
                    frame = seen.0,
                    count = seen.1.len(),
                    buffers = ?buffers,
                    "walls trace: shader-written card buffers merged into title memory in this frame"
                );
            }
            seen.1.clear();
            seen.0 = frame;
        }
        let entry = seen.1.entry(self.start).or_insert((self.len, 0, 0, 0));
        entry.1 += 1;
        entry.2 += fetched as u64;
        entry.3 += written as u64;
    }

    /// After a submission, for a copy in the card's memory: `gpu` is what
    /// the card's side holds at offset `at` on, in a piece the compare
    /// found differing. The bytes shaders wrote (those that differ from the
    /// CPU's side, which is what the card's side held when they started)
    /// go into title memory, from the first to the last of them, as
    /// [`Shadow::copy_back`] puts them; the CPU's side takes the result and
    /// sends it up before the next submission. `title` is scratch memory.
    /// Returns the bytes written to title memory.
    pub(crate) fn card_merge(&self, at: usize, gpu: &[u8], title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_none() || at + gpu.len() > self.len as usize {
            return 0;
        }
        let _mark = crate::landreads::mark(crate::landreads::Who::Landing);
        crate::landreads::fetched_landed(self, gpu.len() as u64, 0);
        crate::cardclass::moved(crate::cardclass::FETCHED, start + at, gpu.len());
        // SAFETY: inside the mapping (checked above); only the submitting
        // thread writes it.
        let old = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
        let Some(first) = first_difference(gpu, old) else {
            return 0;
        };
        let last = last_difference(gpu, old).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, old) = (&gpu[first..=last], &mut old[first..=last]);
        title.clear();
        title.resize(n, 0);
        let mut written = 0;
        if crate::host::read_into((start + at) as *const u8, title) {
            // The stretch as read: what the card did not change is the
            // title's, and may have been written again since.
            // As in `copy_back`: the card's byte where it is not what it
            // was before the submission, else the title's.
            let mut differs = 0u8;
            let was = title.clone();
            for ((t, g), o) in title.iter_mut().zip(gpu).zip(old.iter_mut()) {
                let wrote = if *g != *o { 0xffu8 } else { 0 };
                let merged = (*t & !wrote) | (*g & wrote);
                differs |= merged ^ *t;
                *t = merged;
                *o = merged;
            }
            if differs != 0 {
                written = put_changed(start + at, &was, title);
            }
        } else {
            // Title memory is not mapped there: the copy keeps what the
            // card wrote, as before.
            old.copy_from_slice(gpu);
        }
        // The card's side and its "before" take the result.
        self.card_changed(at, at + n);
        crate::landreads::fetched_landed(self, 0, written as u64);
        written
    }

    /// [`relay`], for a copy in the card's memory: `gpu` is what the
    /// card's side held at offset `at` on when a fetch sent after send
    /// `fetched_after` (`crate::host`'s order of the queue) ran, in a piece
    /// the compare found differing. The bytes that differ from the CPU's
    /// side are what shaders wrote; they go into title memory, from the
    /// first to the last of them, and into the CPU's side. Nothing is sent
    /// up afterwards (the card holds these bytes or newer ones: sending
    /// them up could undo a later flight's write), and the title's other
    /// bytes are left to the refresh.
    ///
    /// Left out: bytes of the CPU's side that hold title bytes the card
    /// had not received when the fetch ran, those still to go up and those
    /// that went up with a later send. There the card's side is the older
    /// one, and taking it for a shader's write would put it over what the
    /// title wrote. Under the CPU side's lock (the snapshot's, which such
    /// a copy has no other use for), as [`Shadow::merge_under_writes`].
    /// `title` is scratch memory. Returns the bytes written to title
    /// memory.
    pub(crate) fn card_merge_relay(&self, at: usize, gpu: &[u8], fetched_after: u64, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        let Some(card) = &self.card else {
            return 0;
        };
        if at + gpu.len() > self.len as usize {
            return 0;
        }
        let _mark = crate::landreads::mark(crate::landreads::Who::Landing);
        crate::landreads::fetched_landed(self, gpu.len() as u64, 0);
        crate::cardclass::moved(crate::cardclass::FETCHED, start + at, gpu.len());
        let _side = self.before.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: inside the mapping (checked above). The offsets are in a
        // range declared and not done with, which no refresh writes; what
        // does write it (the title's bytes put in under shader writes)
        // holds the lock held here.
        let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
        let Some(first) = first_difference(gpu, held) else {
            return 0;
        };
        let last = last_difference(gpu, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, held) = (&gpu[first..=last], &mut held[first..=last]);
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < at + n && b > at).collect();
            sent.near(fetched_after, at, at + n, &mut skip);
            skip
        };
        title.clear();
        title.resize(n, 0);
        let mapped = crate::host::read_into((start + at) as *const u8, title);
        let was = title.clone();
        let mut changed = false;
        for (a, b) in outside(at, at + n, skip) {
            let (a, b) = (a - at, b - at);
            // Title memory that is not mapped: the CPU's side keeps what
            // the card wrote, as before; `title` is scratch then.
            changed |= merge_piece(&gpu[a..b], &mut held[a..b], &mut title[a..b]);
        }
        if !mapped || !changed {
            return 0;
        }
        let put = put_changed(start + at, &was, title);
        crate::landreads::fetched_landed(self, 0, put as u64);
        put
    }
}

/// For tests: copies with no host buffer behind them.
#[cfg(test)]
impl Shadow {
    /// A copy at `data` of title memory `[start, start + len)`, with a card
    /// side if `card`. It is never let go: there is no buffer to release.
    pub(crate) fn unbacked(start: u64, data: *mut u8, len: u64, card: bool) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none(), data, 0, start, len);
        if card {
            shadow.card = Some(Card {
                staging: Some(none()),
                plain: None,
                own: None,
                before: Mutex::default(),
                dirty: Mutex::default(),
                sent: Mutex::default(),
                touched: Default::default(),
                size: len.next_multiple_of(PIECE as u64),
                offset: 0,
            });
        }
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// Shaders of a submission not copied back yet may write title memory
    /// `range` (`None`: none may write any of the copy).
    pub(crate) fn pending_for_test(&self, range: Option<(usize, usize)>) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.clear();
        pending.extend(range);
        self.pending_any.store(!pending.is_empty(), Ordering::Release);
    }

    /// [`Shadow::unbacked`] with no card side, a window of title memory
    /// outside buffers.
    pub(crate) fn unbacked_window(start: u64, data: *mut u8, len: u64) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none(), data, 0, start, len);
        shadow.window = true;
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// What shaders wrote goes into title memory ([`put_changed`]).
    pub(crate) fn put(at: usize, title: &[u8], merged: &[u8]) {
        put_changed(at, title, merged);
    }

    /// What is to go up to the card, noted as sent with `number`, as
    /// [`card_dirty`] does; notes of sends up to `merged` go.
    pub(crate) fn send_up(&self, number: u64, merged: u64) -> Vec<(usize, usize)> {
        let card = self.card.as_ref().unwrap();
        let mut dirty = card.dirty.lock().unwrap();
        let ranges = std::mem::take(&mut *dirty);
        let mut sent = card.sent.lock().unwrap();
        sent.forget(merged);
        sent.note(number, ranges.clone());
        ranges
    }

    /// What is to go up to the card, taken.
    pub(crate) fn take_dirty(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut *self.card.as_ref().unwrap().dirty.lock().unwrap())
    }
}

impl Shadow {
    /// [`Shadow::card_merge_relay`] of several pieces, each within one
    /// 64 KiB block of title memory: from and to (offsets in the copy), and
    /// where the fetched bytes are. On any thread: several may land pieces
    /// of one copy, no two the same bytes. Returns the bytes put into title
    /// memory.
    ///
    /// What is left out is as there, asked once for all of them: the notes
    /// of bytes that went up (or are to go up) behind the fetch only move
    /// from `dirty` to `sent`, with a later number, and grow only by
    /// [`Shadow::merge_under_writes`], which the lock held here keeps out.
    ///
    /// # Safety
    /// The third of each piece is the address of its bytes, which stay as
    /// they are during the call.
    pub(crate) unsafe fn land_card(&self, pieces: &[(usize, usize, usize)], fetched_after: u64, notes: &mut crate::land::Notes) -> u64 {
        // SAFETY: the caller's.
        unsafe { self.land_card_with(pieces, fetched_after, notes, crate::land::echo_reset()) }
    }

    /// [`Shadow::land_card`], and whether the write watch of the pages put
    /// into is reset after each piece (`crate::land::echo_reset`).
    ///
    /// # Safety
    /// [`Shadow::land_card`]'s.
    pub(crate) unsafe fn land_card_with(
        &self,
        pieces: &[(usize, usize, usize)],
        fetched_after: u64,
        notes: &mut crate::land::Notes,
        reset: bool,
    ) -> u64 {
        let Some(card) = &self.card else {
            return 0;
        };
        let waiting = std::time::Instant::now();
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        crate::land::spent(crate::land::stat::LOCK, waiting);
        let (from, to) = pieces.iter().fold((usize::MAX, 0), |(a, b), p| (a.min(p.0), b.max(p.1)));
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < to && b > from).collect();
            sent.near(fetched_after, from, to, &mut skip);
            skip
        };
        let mut put = 0;
        for &(lo, hi, now) in pieces {
            if lo >= hi || hi > self.len as usize {
                continue;
            }
            crate::cardclass::moved(crate::cardclass::FETCHED, self.start as usize + lo, hi - lo);
            let near: Vec<(usize, usize)> = skip.iter().copied().filter(|&(a, b)| a < hi && b > lo).collect();
            let parts: Vec<(usize, usize)> = outside(lo, hi, near).into_iter().map(|(a, b)| (a - lo, b - lo)).collect();
            // SAFETY: inside the mapping (checked above), in a range
            // declared and not done with, which no refresh writes; the
            // title's bytes are kept out by the lock; the caller's.
            // Where title memory is not mapped the CPU's side keeps what
            // the card wrote, as before.
            let merged = unsafe {
                crate::land::piece(self.start as usize + lo, now as *const u8, self.data.add(lo), &parts, true, notes, self, reset)
            };
            self.walls_merged(hi - lo, merged as usize);
            if merged > 0 {
                self.note_landing(lo, hi);
            }
            put += merged;
        }
        crate::landreads::fetched_landed(self, pieces.iter().map(|p| p.1.saturating_sub(p.0) as u64).sum(), put);
        put
    }

    /// [`Shadow::relay_merge`] of a piece `[at, at + n)` (within one 64 KiB
    /// block of title memory) of a copy in the PC's memory; on any thread,
    /// as [`Shadow::land_card`]. The copy is read once and never written.
    /// Returns the bytes put into title memory.
    pub(crate) fn land_back(&self, at: usize, n: usize, notes: &mut crate::land::Notes) -> u64 {
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let waiting = std::time::Instant::now();
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        crate::land::spent(crate::land::stat::LOCK, waiting);
        // The snapshot's memory stays where it is until the range is done
        // with (`copy_back_done`), which comes after this.
        let Some(held) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(Vec::as_mut_ptr) else {
            return 0;
        };
        // SAFETY: inside the copy's mapping (checked above), which only the
        // card writes there, and inside the snapshot's allocation, which
        // holds the copy's length (`writing`): these offsets are in a range
        // declared and not done with, whose bytes it holds, and the lock
        // keeps out what else writes them. Title memory that is not there
        // is looked at again when the next flight that declared the range
        // lands.
        let put = unsafe { crate::land::piece(self.start as usize + at, self.data.add(at), held.add(at), &[(0, n)], false, notes, self, false) };
        crate::landreads::fetched_landed(self, n as u64, put);
        put
    }

    /// What shaders wrote in 64 KiB block `block` (of title memory) of this
    /// copy was put into title memory beside the guard, which was noted as a
    /// write with number `now`, `before` the number of the block's last write
    /// before. If the copy held title memory's bytes of the block ahead of
    /// that it holds them still, and is noted to ([`crate::land`] says why);
    /// whether it was.
    ///
    /// That it did: it took the whole block after that write, and no other
    /// came that is not noted yet. Looked at after the note, whatever comes
    /// later has a number above it: a write of the title's takes the block's
    /// bit, until an asking has noted it.
    pub(crate) fn landed(&self, block: usize, before: u64, now: u64) -> bool {
        let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
            return false;
        };
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let Some(at) = copied.get_mut(page) else {
            return false;
        };
        let held = *at != 0 && *at >= before && crate::watch::block_published(block);
        if held {
            *at = (*at).max(now);
        }
        held
    }

    /// [`Shadow::landed`] of a block whose pages were put at the title's
    /// address, their write watch reset after it and noted with number `now`
    /// (`crate::land::echo_reset`); the pages reset held what the copy holds.
    /// The copy held the rest of the block if it took it after the block's
    /// last noted write: a write of the title's that is not noted yet keeps
    /// its bit, and the next asking notes it above `now`. Whether it was
    /// noted as holding the block.
    pub(crate) fn landed_watched(&self, block: usize, before: u64, now: u64) -> bool {
        let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
            return false;
        };
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let Some(at) = copied.get_mut(page) else {
            return false;
        };
        let held = *at != 0 && *at >= before;
        if held {
            *at = (*at).max(now);
        }
        held
    }
}

#[cfg(test)]
mod land_tests {
    use super::{Card, PIECE, Shadow};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// A copy in the card's memory of title memory at `title` (its card side
    /// is never looked at here), all bytes 0 on the CPU's side.
    fn copy_of(title: usize, len: usize) -> Option<Shadow> {
        let (buffer, data) = crate::host::host()?.shared_buffer(len as u64)?;
        // SAFETY: the mapping, `len` bytes.
        unsafe { std::ptr::write_bytes(data, 0, len) };
        let mut shadow = Shadow::new(buffer.clone(), data, 0, title as u64, len as u64);
        shadow.card = Some(Card {
            staging: Some(buffer),
            plain: None,
            own: None,
            before: Mutex::default(),
            dirty: Mutex::default(),
            sent: Mutex::default(),
                touched: Default::default(),
            size: len as u64,
            offset: 0,
        });
        Some(shadow)
    }

    /// Memory that stays (`crate::watch` knows its addresses): private, or a
    /// view noted as the runtime notes the title's.
    fn memory(len: usize, view: bool) -> usize {
        use windows_sys::Win32::System::Memory as mem;
        // SAFETY: plain allocations of our own.
        unsafe {
            if !view {
                return mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as usize;
            }
            let section = mem::CreateFileMappingW(-1isize as _, std::ptr::null(), mem::PAGE_READWRITE, 0, len as u32, std::ptr::null());
            let at = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, len).Value as usize;
            crate::inplace::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::inplace::title_memory_view(at, len, section as usize, 0);
            at
        }
    }

    fn random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 8) as usize
    }

    /// [`Shadow::land_card`] leaves title memory and the CPU's side as
    /// [`Shadow::card_merge_relay`] does, with title bytes that went up
    /// behind the fetch, or have not gone up, left out.
    #[test]
    fn pieces_land_as_the_merge_one_by_one_lands_them() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        const LEN: usize = 3 * PIECE;
        let mut seed = 0x1234_5678_9abcu64;
        for view in [false, true] {
            let (a, b) = (memory(LEN, view), memory(LEN, view));
            let (Some(one), Some(many)) = (copy_of(a, LEN), copy_of(b, LEN)) else {
                return; // no host GPU
            };
            // SAFETY: the two memories and the two mappings.
            let bytes = |at: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, LEN) };
            for round in 0..40u32 {
                let base: Vec<u8> = (0..LEN).map(|_| random(&mut seed) as u8).collect();
                let (mut held, mut title, mut now) = (base.clone(), base.clone(), base);
                let (mut dirty, mut sent) = (Vec::new(), Vec::new());
                for k in 0..120 {
                    let at = random(&mut seed) % LEN / 4 * 4;
                    let n = (random(&mut seed) % 900 / 4 * 4).min(LEN - at);
                    match k % 4 {
                        0 | 1 => now[at..at + n].fill(random(&mut seed) as u8),
                        2 => title[at..at + n].fill(random(&mut seed) as u8),
                        // Title bytes put into the CPU's side meanwhile.
                        _ => {
                            let byte = random(&mut seed) as u8;
                            held[at..at + n].fill(byte);
                            title[at..at + n].fill(byte);
                            if k % 8 == 3 {
                                dirty.push((at, at + n));
                            } else {
                                sent.push((at, at + n, u64::from(round % 3) + (k as u64 / 16)));
                            }
                        }
                    }
                }
                let after = 4u64;
                for (shadow, at) in [(&one, a), (&many, b)] {
                    crate::watch::writing(at, LEN);
                    bytes(at).copy_from_slice(&title);
                    bytes(shadow.data as usize).copy_from_slice(&held);
                    let card = shadow.card.as_ref().expect("made with one");
                    *card.dirty.lock().unwrap() = dirty.clone();
                    *card.sent.lock().unwrap() = super::SentRuns::of(&sent);
                }
                let pieces: Vec<(usize, usize)> = (0..3).map(|p| (p * PIECE + 16, (p + 1) * PIECE - 4)).collect();
                let mut scratch = Vec::new();
                for &(lo, hi) in &pieces {
                    one.card_merge_relay(lo, &now[lo..hi], after, &mut scratch);
                }
                let addressed: Vec<(usize, usize, usize)> =
                    pieces.iter().map(|&(lo, hi)| (lo, hi, now.as_ptr() as usize + lo)).collect();
                let mut notes = crate::land::Notes::default();
                // SAFETY: the fetched bytes are `now`'s.
                unsafe { many.land_card(&addressed, after, &mut notes) };
                notes.flush();
                assert!(bytes(a) == bytes(b), "title memory, round {round}");
                assert!(bytes(one.data as usize) == bytes(many.data as usize), "the CPU's side, round {round}");
            }
        }
    }

    /// Landings of one copy on several threads, the title writing dwords of
    /// the same blocks, and the title's bytes put into the CPU's side under
    /// the shaders' writes ([`Shadow::merge_under_writes`]), all at once. The
    /// card has never received the title's bytes: what is fetched holds older
    /// ones there, which must not be taken for shaders' writes.
    #[test]
    fn landings_and_title_bytes_going_in_keep_each_others_bytes() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        const BLOCKS: usize = 16;
        const LEN: usize = BLOCKS * PIECE;
        let title = memory(LEN, true);
        let Some(shadow) = copy_of(title, LEN) else {
            return; // no host GPU
        };
        shadow.pending.lock().unwrap().push((title, title + LEN));
        shadow.pending_any.store(true, Ordering::Release);
        // SAFETY: committed, aligned; touched as atomics or by the landing's
        // stores of whole dwords.
        let dword = |i: usize| unsafe { &*((title + i * 4) as *const AtomicU32) };
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut value = 1u32;
                while !stop.load(Ordering::Relaxed) {
                    for i in (1..LEN / 4).step_by(4 * 331) {
                        assert_eq!(dword(i).swap(value, Ordering::Relaxed), value - 1, "dword {i}: undone");
                    }
                    value += 1;
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                value - 1
            });
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let mut runs = usize::MAX;
                    assert!(!shadow.merge_under_writes(title, LEN, &mut runs));
                    // Sent up, as the preparing of a submission would: noted
                    // with a number behind the fetches'.
                    let card = shadow.card.as_ref().expect("made with one");
                    let mut dirty = card.dirty.lock().unwrap();
                    let mut sent = card.sent.lock().unwrap();
                    sent.note(9, std::mem::take(&mut *dirty));
                }
            });
            let mut now = vec![0u8; LEN];
            for round in 1..200u32 {
                for block in (0..BLOCKS).filter(|b| !(*b as u32 * 5 + round).is_multiple_of(3)) {
                    for i in (block * PIECE / 4 + 3..(block + 1) * PIECE / 4).step_by(4) {
                        now[i * 4..i * 4 + 4].copy_from_slice(&(round << 20 | i as u32).to_le_bytes());
                    }
                }
                let at = now.as_ptr() as usize;
                crate::land::each(BLOCKS, &|b| {
                    let mut notes = crate::land::Notes::default();
                    let (lo, hi) = (b * PIECE, (b + 1) * PIECE);
                    // SAFETY: the fetched bytes are `now`'s; each block once.
                    unsafe { shadow.land_card(&[(lo, hi, at + lo)], 8, &mut notes) };
                    notes.flush();
                });
                for i in (3..LEN / 4).step_by(4 * 53) {
                    let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().expect("four"));
                    assert_eq!(dword(i).load(Ordering::Relaxed), expect, "round {round} dword {i}");
                }
            }
            stop.store(true, Ordering::Relaxed);
            let last = writer.join().expect("nothing undone");
            assert!((1..LEN / 4).step_by(4 * 331).all(|i| dword(i).load(Ordering::Relaxed) == last));
        });
    }
}

/// The write watch reset after a landing (`crate::land::echo_reset`).
#[cfg(test)]
mod echo_reset_tests {
    use super::{PAGE, Shadow};
    use crate::land::{RESET, reset};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use windows_sys::Win32::System::Memory::{GetWriteWatch, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, ResetWriteWatch, VirtualAlloc};

    const K: usize = 4096;
    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// Memory of ours, kept: title memory (the journal knows its addresses
    /// from then on), and the copies' CPU sides. Write-watched or not.
    ///
    /// Its pages are made present and the kernel's bits cleared: a page's
    /// first touch, a read too, counts as a write (the title's memory was
    /// touched long before).
    fn memory(len: usize, watched: bool) -> usize {
        let watch = if watched { MEM_WRITE_WATCH } else { 0 };
        // SAFETY: a plain allocation, made present and its watch reset.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | watch, PAGE_READWRITE) as usize;
            assert_ne!(at, 0);
            std::ptr::write_bytes(at as *mut u8, 0, len);
            if watched {
                assert_eq!(ResetWriteWatch(at as *const _, len), 0);
            }
            at
        }
    }

    fn bytes(at: usize, len: usize) -> &'static [u8] {
        // SAFETY: memory of ours, kept.
        unsafe { std::slice::from_raw_parts(at as *const u8, len) }
    }

    /// The 4 KiB pages of `[at, at + len)` the kernel holds written, by
    /// number from `at` (left as they are).
    fn kernel_bits(at: usize, len: usize) -> Vec<usize> {
        let mut found = vec![0usize; len / K];
        let (mut count, mut granularity) = (found.len(), 0u32);
        // SAFETY: the answer holds `count` entries.
        let failed = unsafe { GetWriteWatch(0, at as *const _, len, found.as_mut_ptr().cast(), &mut count, &mut granularity) } != 0;
        assert!(!failed);
        found[..count].iter().map(|&page| (page - at) / K).collect()
    }

    /// A copy in the card's memory of `[title, title + len)` (nothing behind
    /// its card side) that took all of it.
    fn taken(title: usize, len: usize) -> Arc<Shadow> {
        let copy = Shadow::unbacked(title as u64, memory(len, false) as *mut u8, len as u64, true);
        copy.update(title, len);
        copy.take_dirty();
        copy
    }

    /// What the card wrote, `now` (from the copy's start), landed through
    /// `copy` in `[lo, hi)` (offsets, inside one 64 KiB block), the write
    /// watch reset after it.
    fn land(copy: &Shadow, lo: usize, hi: usize, now: &[u8]) {
        let mut notes = crate::land::Notes::default();
        // SAFETY: `now` holds the piece's bytes.
        unsafe { copy.land_card_with(&[(lo, hi, now.as_ptr() as usize + lo)], 0, &mut notes, true) };
        notes.flush();
    }

    /// The copy's bytes as the card has them, with new bytes in pages
    /// `pages` of the first block (every dword but those the title's writer
    /// keeps, below).
    fn card_bytes(copy: &Shadow, len: usize, pages: std::ops::Range<usize>, round: u32) -> Vec<u8> {
        let mut now = bytes(copy.data as usize, len).to_vec();
        for i in (pages.start * K / 4..pages.end * K / 4).filter(|i| i % 4 == 3) {
            now[i * 4..i * 4 + 4].copy_from_slice(&(round << 20 | i as u32 | 0x0101_0101).to_le_bytes());
        }
        now
    }

    fn copied(copy: &Shadow, block: usize) -> u64 {
        copy.copied.lock().unwrap()[block]
    }

    /// 1. A landing leaves no kernel bit; the journal has a note of the
    /// pages; the copy is noted as holding the block with that number, and
    /// the next refresh copies nothing.
    #[test]
    fn a_landing_is_not_taken_again_by_its_copy() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        let title = memory(2 * PAGE, true);
        let copy = taken(title, 2 * PAGE);
        let before = copied(&copy, 0);
        let held = RESET[reset::HELD].load(Ordering::Relaxed);
        land(&copy, 0, PAGE, &card_bytes(&copy, 2 * PAGE, 2..6, 1));
        assert_eq!(kernel_bits(title, 2 * PAGE), Vec::<usize>::new());
        assert!(bytes(title, 2 * PAGE) == bytes(copy.data as usize, 2 * PAGE));
        assert!(RESET[reset::HELD].load(Ordering::Relaxed) > held);
        let noted = copied(&copy, 0);
        assert!(noted > before, "noted as holding the block");
        let (_, written) = crate::watch::writes(title, title + 2 * PAGE, true).expect("watched");
        assert_eq!(written.iter().find(|w| w.0 == title / PAGE).map(|w| w.1), Some(noted), "{written:?}");
        assert_eq!(copy.update(title, 2 * PAGE), 0);
        assert_eq!(copy.take_dirty(), []);
    }

    /// 2. A byte the title writes between the merge and the reset: the copy
    /// is not noted, and its next refresh takes the byte.
    #[test]
    fn a_title_write_before_the_reset_is_taken() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        let title = memory(PAGE, true);
        let copy = taken(title, PAGE);
        let before = copied(&copy, 0);
        crate::land::BEFORE_RESET_IN_TEST.set(Some(Box::new(move |from: usize, _: usize| {
            // SAFETY: title memory of the test.
            unsafe { ((from + K + 10) as *mut u8).write_volatile(0xab) };
        })));
        let too = RESET[reset::TITLE_TOO].load(Ordering::Relaxed);
        land(&copy, 0, PAGE, &card_bytes(&copy, PAGE, 1..4, 1));
        crate::land::BEFORE_RESET_IN_TEST.set(None);
        assert!(RESET[reset::TITLE_TOO].load(Ordering::Relaxed) > too);
        assert_eq!(copied(&copy, 0), before, "not noted");
        assert!(copy.update(title, PAGE) > 0);
        assert_eq!(bytes(copy.data as usize, PAGE)[2 * K + 10], 0xab);
        assert!(bytes(title, PAGE) == bytes(copy.data as usize, PAGE));
        assert_eq!(copy.take_dirty(), [(2 * K, 3 * K)]);
    }

    /// 3. A byte the title writes after the reset: the next refresh takes
    /// its 4 KiB alone.
    #[test]
    fn a_title_write_after_the_reset_is_taken() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        let title = memory(PAGE, true);
        let copy = taken(title, PAGE);
        land(&copy, 0, PAGE, &card_bytes(&copy, PAGE, 2..9, 1));
        // SAFETY: title memory of the test.
        unsafe { ((title + 5 * K + 64) as *mut u8).write_volatile(0xcd) };
        assert_eq!(kernel_bits(title, PAGE), [5]);
        assert!(copy.update(title, PAGE) > 0);
        assert_eq!(copy.take_dirty(), [(5 * K, 6 * K)]);
        assert!(bytes(title, PAGE) == bytes(copy.data as usize, PAGE));
    }

    /// 4. Memory the kernel does not watch, and a view: the reset is
    /// refused, and the copy is not noted, as before.
    #[test]
    fn memory_not_watched_refuses_the_reset() {
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        // SAFETY: a pagefile section of our own and a view of it (not told
        // to the layer as title memory: landed at its own address).
        let view = unsafe {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, PAGE as u32, std::ptr::null());
            assert!(!section.is_null());
            MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, PAGE).Value as usize
        };
        for title in [memory(PAGE, false), view] {
            assert_ne!(title, 0);
            let copy = Shadow::unbacked(title as u64, memory(PAGE, false) as *mut u8, PAGE as u64, true);
            copy.copied.lock().unwrap()[0] = 1;
            let refused = RESET[reset::REFUSED].load(Ordering::Relaxed);
            let now = card_bytes(&copy, PAGE, 1..3, 1);
            land(&copy, 0, PAGE, &now);
            assert!(RESET[reset::REFUSED].load(Ordering::Relaxed) > refused);
            assert_eq!(copied(&copy, 0), 1, "not noted");
            assert!(bytes(title, PAGE) == &now[..], "landed all the same");
        }
    }

    /// 5. Another copy of the same memory takes the landed pages at its
    /// next refresh.
    #[test]
    fn another_copy_takes_what_was_landed() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        let title = memory(PAGE, true);
        let (one, other) = (taken(title, PAGE), taken(title, PAGE));
        land(&one, 0, PAGE, &card_bytes(&one, PAGE, 3..7, 1));
        assert!(other.update(title, PAGE) > 0);
        assert!(bytes(title, PAGE) == bytes(other.data as usize, PAGE));
        assert_eq!(one.update(title, PAGE), 0);
    }

    /// 6. A piece that begins and ends inside a 4 KiB page: those two pages
    /// keep their kernel bit.
    #[test]
    fn pages_partly_in_the_piece_keep_their_bit() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        let title = memory(PAGE, true);
        let copy = taken(title, PAGE);
        land(&copy, 100, 5 * K + 52, &card_bytes(&copy, PAGE, 0..6, 1));
        assert_eq!(kernel_bits(title, PAGE), [0, 5]);
        assert!(copy.update(title, PAGE) > 0);
        assert!(bytes(title, PAGE) == bytes(copy.data as usize, PAGE));
    }

    /// 6b. A range that holds a page in part (round 14, `VICTORY_PART_TAKEN`):
    /// taken once, then left as it is until the title writes in the 4 KiB
    /// parts it meets; a write elsewhere in the page leaves it as it is too.
    #[test]
    fn a_part_of_a_page_is_taken_again_only_once_written_in() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        assert!(super::part_taken_on());
        let title = memory(2 * PAGE, true);
        // A copy that never takes the first page whole.
        let copy = Shadow::unbacked(title as u64, memory(2 * PAGE, false) as *mut u8, (2 * PAGE) as u64, false);
        let (a, z) = (title + 100, title + 7 * K);
        assert!(copy.update(a, z - a) > 0, "taken the first time");
        assert_eq!(copy.update(a, z - a), 0, "as it was");
        assert_eq!(copy.update(a + 8, 4 * K), 0, "a part of it: as it was");
        // SAFETY: title memory of the test.
        unsafe { ((title + 12 * K) as *mut u8).write_volatile(0x5a) };
        assert_eq!(copy.update(a, z - a), 0, "written elsewhere in the page: as it was");
        // SAFETY: as above.
        unsafe { ((title + 3 * K + 9) as *mut u8).write_volatile(0xa5) };
        assert!(copy.update(a, z - a) > 0, "written in it: taken again");
        assert_eq!(bytes(copy.data as usize, 2 * PAGE)[3 * K + 9], 0xa5);
        assert_eq!(copy.update(a, z - a), 0, "and then as it was");
        assert!(copy.update(a, 9 * K) > 0, "a range beyond what was taken is taken");
        assert_eq!(bytes(copy.data as usize, 2 * PAGE)[12 * K], 0, "what it does not hold is not taken");
        assert!(copy.update(title, 2 * PAGE) > 0);
        assert_eq!(bytes(copy.data as usize, 2 * PAGE)[12 * K], 0x5a);
    }

    /// 7. Landings on several threads, a writer of the title's in the same
    /// pages (other dwords) and refreshes of another copy, all at once:
    /// nothing is lost, for either copy.
    #[test]
    fn landings_writes_and_refreshes_at_once_lose_nothing() {
        let _one = crate::watch::one_test_at_a_time();
        assert!(crate::safecopy::on());
        const BLOCKS: usize = 8;
        const LEN: usize = BLOCKS * PAGE;
        let title = memory(LEN, true);
        let (one, other) = (taken(title, LEN), taken(title, LEN));
        // SAFETY: committed, aligned; touched as atomics or by the landing's
        // stores of whole dwords (others).
        let dword = |i: usize| unsafe { &*((title + i * 4) as *const AtomicU32) };
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut value = 1u32;
                while !stop.load(Ordering::Relaxed) {
                    for i in (1..LEN / 4).step_by(4 * 211) {
                        assert_eq!(dword(i).swap(value, Ordering::Relaxed), value - 1, "dword {i}: undone");
                    }
                    value += 1;
                    std::thread::yield_now();
                }
                value - 1
            });
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    other.update(title, LEN);
                    other.take_dirty();
                }
            });
            let mut seed = 0x2545_f491_4f6c_dd1du64;
            for round in 1..150u32 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let mut now = bytes(one.data as usize, LEN).to_vec();
                for block in 0..BLOCKS {
                    let first = (seed as usize >> (block * 3)) % 12;
                    let pages = block * 16 + first..block * 16 + first + 1 + (seed as usize >> (block * 5)) % 4;
                    for i in (pages.start * K / 4..pages.end * K / 4).filter(|i| i % 4 == 3) {
                        now[i * 4..i * 4 + 4].copy_from_slice(&(round << 20 | i as u32 | 0x0101_0101).to_le_bytes());
                    }
                }
                let at = now.as_ptr() as usize;
                crate::land::each(BLOCKS, &|b| {
                    let mut notes = crate::land::Notes::default();
                    // SAFETY: the bytes of `now`; each block once.
                    unsafe { one.land_card_with(&[(b * PAGE, (b + 1) * PAGE, at + b * PAGE)], 0, &mut notes, true) };
                    notes.flush();
                });
                for i in (3..LEN / 4).step_by(4 * 97) {
                    let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().expect("four"));
                    assert_eq!(dword(i).load(Ordering::Relaxed), expect, "round {round} dword {i}");
                }
                one.update(title, LEN);
                one.take_dirty();
            }
            stop.store(true, Ordering::Relaxed);
            let last = writer.join().expect("nothing undone");
            assert!((1..LEN / 4).step_by(4 * 211).all(|i| dword(i).load(Ordering::Relaxed) == last));
        });
        one.update(title, LEN);
        other.update(title, LEN);
        assert!(bytes(title, LEN) == bytes(one.data as usize, LEN), "a write was lost to the copy landed through");
        assert!(bytes(title, LEN) == bytes(other.data as usize, LEN), "a write was lost to the other copy");
    }
}

/// The first copy of a new window ahead (`copy_ahead`, `Shadow::hand_ahead`):
/// its bookkeeping against the refreshes, without a device.
#[cfg(test)]
mod ahead_tests {
    use super::{
        A_FOUND, A_LATE, A_SAVED, A_WAITS, AHEAD, AHEAD_BEGUN_IN_TEST, AHEAD_DONE, AHEAD_IDLE, AHEAD_RUNNING, Job, PAGE, STAMPED_IN_TEST,
        Shadow, Workers, later_at_once,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, ResetWriteWatch, VirtualAlloc};

    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// Memory of ours, kept, made present and (`watched`) its watch reset,
    /// as `echo_reset_tests` makes it.
    fn memory(len: usize, watched: bool) -> usize {
        let watch = if watched { MEM_WRITE_WATCH } else { 0 };
        // SAFETY: a plain allocation, made present and its watch reset.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | watch, PAGE_READWRITE) as usize;
            assert_ne!(at, 0);
            std::ptr::write_bytes(at as *mut u8, 0, len);
            if watched {
                assert_eq!(ResetWriteWatch(at as *const _, len), 0);
            }
            at
        }
    }

    fn bytes(at: usize, len: usize) -> &'static [u8] {
        // SAFETY: memory of ours, kept.
        unsafe { std::slice::from_raw_parts(at as *const u8, len) }
    }

    /// The title writes `[at, at + len)` with bytes made from `seed`.
    fn write(at: usize, len: usize, seed: u8) {
        for i in 0..len {
            // SAFETY: title memory of the test.
            unsafe { ((at + i) as *mut u8).write_volatile((i as u8).wrapping_mul(31).wrapping_add(seed)) };
        }
    }

    fn count(i: usize) -> u64 {
        AHEAD[i].load(Ordering::Relaxed)
    }

    /// A window of `[title, title + len)` just made, its first copy handed
    /// out (as `loose` marks it before the table holds it).
    fn marked(title: usize, len: usize) -> Arc<Shadow> {
        let copy = Shadow::unbacked(title as u64, memory(len, false) as *mut u8, len as u64, false);
        assert!(copy.mark_ahead());
        copy
    }

    /// Two takers of one page: a refresh that comes while the copy ahead
    /// runs (its pages perhaps stamped, their bytes not in) waits for it,
    /// says nothing from the stamps meanwhile, and then finds every page
    /// taken, the bytes the title's.
    #[test]
    fn a_refresh_waits_for_the_copy_ahead_it_meets_running() {
        let _one = crate::watch::one_test_at_a_time();
        const LEN: usize = 4 * PAGE;
        let title = memory(LEN, true);
        write(title, LEN, 7);
        let copy = marked(title, LEN);
        let (waits, found, saved) = (count(A_WAITS), count(A_FOUND), count(A_SAVED));
        let (begun_tx, begun_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (started, done) = (AtomicBool::new(false), AtomicBool::new(false));
        std::thread::scope(|s| {
            let job = copy.clone();
            let ahead = s.spawn(move || {
                AHEAD_BEGUN_IN_TEST.set(Some(Box::new(move || {
                    begun_tx.send(()).expect("the test waits");
                    go_rx.recv().expect("the test says go");
                })));
                let ran = job.run_ahead(title, title + LEN);
                AHEAD_BEGUN_IN_TEST.set(None);
                ran
            });
            begun_rx.recv().expect("begun");
            assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_RUNNING);
            let refresh = s.spawn(|| {
                started.store(true, Ordering::Release);
                let n = copy.update(title, LEN);
                done.store(true, Ordering::Release);
                n
            });
            while !started.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!done.load(Ordering::Acquire), "the refresh went on while the copy ahead ran");
            assert!(!copy.nothing_new(title, LEN), "nothing may be said from stamps a copy ahead may have set alone");
            go_tx.send(()).expect("the copy ahead waits");
            assert!(ahead.join().expect("no panic"), "the copy ahead ran");
            assert_eq!(refresh.join().expect("no panic"), 0, "the refresh found every page taken ahead");
        });
        assert!(bytes(title, LEN) == bytes(copy.data as usize, LEN));
        assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_IDLE);
        assert_eq!(count(A_WAITS) - waits, 1, "the wait counted");
        assert_eq!(count(A_FOUND) - found, 1);
        assert_eq!(count(A_SAVED) - saved, LEN as u64);
        assert_eq!(copy.update(title, LEN), 0);
    }

    /// The write watch: a title write after the copy ahead stamped its pages
    /// and before it read them, and one after it ended, are both in the copy
    /// once the refresh at preparing has run; nothing is lost between "asked"
    /// and "copied".
    #[test]
    fn title_writes_around_the_copy_ahead_reach_the_copy() {
        let _one = crate::watch::one_test_at_a_time();
        const LEN: usize = 2 * PAGE;
        let title = memory(LEN, true);
        write(title, LEN, 3);
        let copy = marked(title, LEN);
        STAMPED_IN_TEST.set(Some(Box::new(move || {
            // SAFETY: title memory of the test.
            unsafe { ((title + PAGE + 100) as *mut u8).write_volatile(0xab) };
        })));
        assert!(copy.run_ahead(title, title + LEN));
        STAMPED_IN_TEST.set(None);
        assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_DONE);
        // After the copy ahead, before the refresh.
        // SAFETY: title memory of the test.
        unsafe { ((title + 10) as *mut u8).write_volatile(0xcd) };
        assert!(copy.update(title, LEN) > 0, "the write after the copy ahead is taken");
        assert!(bytes(title, LEN) == bytes(copy.data as usize, LEN));
        assert_eq!(bytes(copy.data as usize, LEN)[PAGE + 100], 0xab);
        assert_eq!(bytes(copy.data as usize, LEN)[10], 0xcd);
        assert_eq!(copy.update(title, LEN), 0, "and nothing more");
        // A write inside the copy ahead's range that it read before: the
        // next refresh takes it all the same.
        let other = marked(title, LEN);
        assert!(other.run_ahead(title, title + LEN));
        // SAFETY: title memory of the test.
        unsafe { ((title + 2 * PAGE - 1) as *mut u8).write_volatile(0xef) };
        assert!(other.update(title, LEN) > 0);
        assert!(bytes(title, LEN) == bytes(other.data as usize, LEN));
    }

    /// A refresh that comes before a kept thread began the copy ahead takes
    /// it back and copies itself; the kept thread then does nothing. A window
    /// the table let go before its job ran is held by the job, copied, and
    /// left marked as never seen (what `Drop` counts as copied for nothing).
    #[test]
    fn a_copy_ahead_taken_back_does_nothing_and_one_let_go_is_held_by_its_job() {
        let _one = crate::watch::one_test_at_a_time();
        let title = memory(PAGE, true);
        write(title, PAGE, 11);
        let copy = marked(title, PAGE);
        let job = {
            let held = copy.clone();
            move || held.run_ahead(title, title + PAGE)
        };
        let late = count(A_LATE);
        assert!(copy.update(title, PAGE) > 0, "the refresh copies it itself");
        assert_eq!(count(A_LATE) - late, 1);
        assert!(!job(), "taken back: the kept thread does nothing");
        assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_IDLE);
        assert!(bytes(title, PAGE) == bytes(copy.data as usize, PAGE));

        let other = marked(title, PAGE);
        let job = {
            let held = other.clone();
            move || held.run_ahead(title, title + PAGE)
        };
        let weak = Arc::downgrade(&other);
        // The table's hold goes (an unbacked copy is never dropped: no
        // buffer to release).
        drop(other);
        assert!(job(), "the job holds the window");
        let other = weak.upgrade().expect("kept");
        assert_eq!(other.ahead.load(Ordering::Acquire), AHEAD_DONE, "copied, never seen: counted as for nothing if let go so");
        assert!(bytes(title, PAGE) == bytes(other.data as usize, PAGE));
        assert!(!other.nothing_new(title, PAGE));
        assert_eq!(other.update(title, PAGE), 0);
        assert_eq!(other.ahead.load(Ordering::Acquire), AHEAD_IDLE);
    }

    /// A window in the table, its part of a read marked for a copy ahead
    /// (`copy_streamed`, without the kept threads).
    fn streamed(title: usize, len: usize) -> Arc<Shadow> {
        let copy = Shadow::unbacked_window(title as u64, memory(len, false) as *mut u8, len as u64);
        mark_streamed(&copy);
        copy
    }

    fn mark_streamed(copy: &Shadow) {
        assert!(copy.ahead.compare_exchange(AHEAD_IDLE, super::AHEAD_QUEUED, Ordering::AcqRel, Ordering::Acquire).is_ok());
        copy.ahead_streamed.store(true, Ordering::Relaxed);
    }

    fn streamed_count(i: usize) -> u64 {
        super::STREAMED[i].load(Ordering::Relaxed)
    }

    /// Round 16 D: a copy of streamed bytes into a window in the table begins
    /// only with nothing counted in the window (a refresh, a look at its
    /// stamps); with one in, it gives the window back, copying nothing, and
    /// the refresh does the work. With none it copies, and the refresh after
    /// it finds every page taken, settling it without counting it as a new
    /// window's first copy.
    #[test]
    fn a_copy_of_streamed_bytes_begins_only_with_nothing_in_the_window() {
        let _one = crate::watch::one_test_at_a_time();
        const LEN: usize = 2 * PAGE;
        let title = memory(LEN, true);
        write(title, LEN, 21);
        let copy = streamed(title, LEN);
        let busy = streamed_count(super::S_BUSY);
        copy.users.fetch_add(1, Ordering::SeqCst);
        copy.run_streamed(title, title + LEN);
        copy.users.fetch_sub(1, Ordering::SeqCst);
        assert_eq!(streamed_count(super::S_BUSY) - busy, 1);
        assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_IDLE, "given back");
        assert!(bytes(copy.data as usize, LEN).iter().all(|&b| b == 0), "nothing copied");
        assert!(copy.update(title, LEN) > 0, "the refresh takes it");
        assert!(bytes(title, LEN) == bytes(copy.data as usize, LEN));

        let other = streamed(title, LEN);
        let (copied, found) = (streamed_count(super::S_COPIED), count(A_FOUND));
        other.run_streamed(title, title + LEN);
        assert_eq!(streamed_count(super::S_COPIED) - copied, 1);
        assert_eq!(other.ahead.load(Ordering::Acquire), AHEAD_DONE);
        assert!(bytes(title, LEN) == bytes(other.data as usize, LEN));
        assert!(!other.nothing_new(title, LEN), "not said from stamps of a copy not yet seen");
        assert_eq!(other.update(title, LEN), 0, "every page taken ahead");
        assert_eq!(other.ahead.load(Ordering::Acquire), AHEAD_IDLE);
        assert_eq!(count(A_FOUND), found, "not counted with the first copies of new windows");
        assert!(!other.ahead_streamed.load(Ordering::Relaxed));
        // Written again, read again: the next copy ahead takes only that.
        // SAFETY: title memory of the test.
        unsafe { ((title + PAGE + 5) as *mut u8).write_volatile(0x5a) };
        mark_streamed(&other);
        other.run_streamed(title, title + LEN);
        assert_eq!(bytes(other.data as usize, LEN)[PAGE + 5], 0x5a);
        assert_eq!(other.update(title, LEN), 0);
    }

    /// A refresh that comes before the kept thread began a copy of streamed
    /// bytes takes it back (counted as the streamed copies'), and the kept
    /// thread then does nothing; a window with shaders' writes pending is
    /// given back at the start.
    #[test]
    fn a_copy_of_streamed_bytes_taken_back_or_no_plain_window_does_nothing() {
        let _one = crate::watch::one_test_at_a_time();
        let title = memory(PAGE, true);
        write(title, PAGE, 33);
        let copy = streamed(title, PAGE);
        let (late, first_late) = (streamed_count(super::S_LATE), count(A_LATE));
        assert!(copy.update(title, PAGE) > 0, "the refresh copies it itself");
        assert_eq!(streamed_count(super::S_LATE) - late, 1);
        assert_eq!(count(A_LATE), first_late);
        let copied = streamed_count(super::S_COPIED);
        copy.run_streamed(title, title + PAGE);
        assert_eq!(streamed_count(super::S_COPIED), copied, "taken back: nothing done");
        assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_IDLE);

        let other = streamed(title, PAGE);
        other.pending_for_test(Some((title, title + 64)));
        let busy = streamed_count(super::S_BUSY);
        other.run_streamed(title, title + PAGE);
        assert_eq!(streamed_count(super::S_BUSY) - busy, 1, "shaders may be writing it: no plain window");
        assert_eq!(other.ahead.load(Ordering::Acquire), AHEAD_IDLE);
        other.pending_for_test(None);
    }

    /// Through the kept threads, as `loose` hands it over: whatever the order
    /// (taken back, waited for, found done), the refresh ends with the
    /// title's bytes and the copy settled.
    #[test]
    fn handed_to_the_kept_threads_the_refresh_ends_with_the_titles_bytes() {
        let _one = crate::watch::one_test_at_a_time();
        const LEN: usize = 3 * PAGE;
        for round in 0..20u8 {
            let title = memory(LEN, true);
            write(title, LEN, round);
            let copy = marked(title, LEN);
            copy.hand_ahead(title, title + LEN);
            if round % 2 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            copy.update(title, LEN);
            assert!(bytes(title, LEN) == bytes(copy.data as usize, LEN), "round {round}");
            assert_eq!(copy.ahead.load(Ordering::Acquire), AHEAD_IDLE, "round {round}");
        }
    }

    /// The kept threads take jobs nobody waits for at most
    /// [`later_at_once`] at a time.
    #[test]
    fn jobs_nobody_waits_for_run_a_few_at_a_time() {
        let workers = Workers {
            jobs: std::sync::Mutex::new(std::collections::VecDeque::new()),
            more: std::sync::Condvar::new(),
            there: AtomicUsize::new(0),
            later: std::sync::Mutex::new(std::collections::VecDeque::new()),
            later_queued: AtomicUsize::new(0),
            later_running: AtomicUsize::new(0),
        };
        assert!(workers.take_later().is_none());
        let most = later_at_once();
        for _ in 0..most + 2 {
            workers.later.lock().unwrap().push_back(Box::new(|| {}) as Job);
            workers.later_queued.fetch_add(1, Ordering::AcqRel);
        }
        let taken: Vec<Job> = (0..most).map(|_| workers.take_later().expect("room")).collect();
        assert!(workers.take_later().is_none(), "no more than {most} at once");
        for job in taken {
            job();
            workers.later_done();
        }
        for _ in 0..2 {
            let job = workers.take_later().expect("one left");
            job();
            workers.later_done();
        }
        assert!(workers.take_later().is_none(), "none left");
    }
}

struct Entry {
    end: u64,
    shadow: Option<Arc<Shadow>>,
}

/// Title buffers by (start address, resource), with their copy once made.
///
/// Read by every view a draw names, on all recording threads at once, and
/// written when a buffer comes, goes or gets its copy: readers share it.
static BUFFERS: std::sync::RwLock<BTreeMap<(u64, usize), Entry>> = std::sync::RwLock::new(BTreeMap::new());

/// The map to change. Whoever changes what an ask in `[start, end)` finds
/// calls [`changed`] for that range under it, before the change.
fn buffers() -> std::sync::RwLockWriteGuard<'static, BTreeMap<(u64, usize), Entry>> {
    // (Timed only when taken by another, as the other waits of the line.)
    if let Ok(map) = BUFFERS.try_write() {
        return map;
    }
    let _wait = crate::list::thin::timed(crate::list::thin::Cost::Lock);
    BUFFERS.write().unwrap_or_else(|e| e.into_inner())
}

/// Counts of changes to [`BUFFERS`] by 16 MiB of title memory (a hash of
/// it): what a thread remembers of an ask ([`FOUND`]) holds while the counts
/// over the ask stay the same (`VICTORY_FOUND_SCOPED`, on; `0`: one count
/// for all, [`BUFFERS_CHANGED`]). With one count, every buffer the title
/// made or let go, and every copy made, while the player moved made every
/// translating thread look up every buffer anew: the lookups were a sixth
/// of those threads' time in a profile while driving.
static SCOPES: [AtomicU64; SCOPE_COUNT] = [const { AtomicU64::new(0) }; SCOPE_COUNT];
const SCOPE_COUNT: usize = 4096;
const SCOPE_SHIFT: u32 = 24;
/// Changes counted in [`SCOPES`], for [`copies_changed`].
static SCOPED_CHANGES: AtomicU64 = AtomicU64::new(0);

fn scoped_on() -> bool {
    crate::toggled!("VICTORY_FOUND_SCOPED")
}

/// The scopes `[start, end)` lies in, if not too many.
fn scopes(start: u64, end: u64) -> Option<std::ops::RangeInclusive<u64>> {
    let (first, last) = (start >> SCOPE_SHIFT, end.saturating_sub(1).max(start) >> SCOPE_SHIFT);
    (last - first < 256).then_some(first..=last)
}

/// What an ask in `[start, end)` finds may change (called under the map's
/// write lock, before the change).
fn changed(start: u64, end: u64) {
    match scopes(start, end).filter(|_| scoped_on()) {
        Some(range) => {
            for s in range {
                SCOPES[s as usize % SCOPE_COUNT].fetch_add(1, Ordering::SeqCst);
            }
            SCOPED_CHANGES.fetch_add(1, Ordering::SeqCst);
        }
        None => {
            BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// The counts an ask of `[address, address + len)` is answered at: the one
/// for all and its scopes'. `None`: too wide to remember.
fn stamp(address: u64, len: u64) -> Option<(u64, u64)> {
    let global = BUFFERS_CHANGED.load(Ordering::SeqCst);
    if !scoped_on() {
        return Some((global, 0));
    }
    let range = scopes(address, address.saturating_add(len.max(1)))?;
    if range.end() - range.start() >= 16 {
        return None;
    }
    let mut sum = 0u64;
    for s in range {
        sum = sum.wrapping_mul(31).wrapping_add(SCOPES[s as usize % SCOPE_COUNT].load(Ordering::SeqCst));
    }
    Some((global, sum))
}

/// How often [`BUFFERS`] was taken to be changed.
static BUFFERS_CHANGED: AtomicU64 = AtomicU64::new(1);

/// How often a window went into [`LOOSE`] or out of it (counted under its
/// lock, before the change, as [`BUFFERS_CHANGED`] is).
static LOOSE_CHANGED: AtomicU64 = AtomicU64::new(0);

/// A count that moves whenever the tables copies are found in change
/// ([`BUFFERS`], [`LOOSE`]): while it stays the same, [`find`] and
/// [`find_any`] give for an ask the copy they gave before. Read before the
/// lookup whose answer is kept with it (`draw.rs` memos): a change under
/// way then shows as a count that moved since.
pub(crate) fn copies_changed() -> u64 {
    BUFFERS_CHANGED
        .load(Ordering::SeqCst)
        .wrapping_add(LOOSE_CHANGED.load(Ordering::SeqCst))
        .wrapping_add(SCOPED_CHANGES.load(Ordering::SeqCst))
}

/// The three counts [`copies_changed`] adds, each on its own:
/// [`BUFFERS_CHANGED`], [`LOOSE_CHANGED`], [`SCOPED_CHANGES`]. They count
/// every increment of theirs, so the bind census (`crate::census`) tells
/// how often each moved by the difference between two lines, with nothing
/// counted where they move.
pub(crate) fn copies_counts() -> [u64; 3] {
    [
        BUFFERS_CHANGED.load(Ordering::Relaxed),
        LOOSE_CHANGED.load(Ordering::Relaxed),
        SCOPED_CHANGES.load(Ordering::Relaxed),
    ]
}

/// Answers a thread remembers.
const FOUND_MOST: usize = 4096;

/// An ask (address, bytes), the count of changes it was answered at, and the
/// answer.
type Found = (u64, u64, (u64, u64), std::sync::Weak<Shadow>);

thread_local! {
    /// The last answers of [`lookup`] out of [`BUFFERS`], by a hash of the
    /// ask: the same buffers are asked about draw after draw, from five
    /// threads, each time through the map's lock and a dozen of its nodes
    /// (7 % of the recording threads' time, profile waits-1).
    static FOUND: std::cell::RefCell<Vec<Found>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether [`FOUND`] is kept (`VICTORY_QUICK_FIND=0`: not).
fn quick_find() -> bool {
    crate::toggled!("VICTORY_QUICK_FIND")
}

#[inline]
fn found_at(address: u64, len: u64) -> usize {
    let h = (address ^ len.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 52) as usize & (FOUND_MOST - 1)
}

/// What this thread remembers of an ask, if nothing changed since.
fn found(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let changed = stamp(address, len)?;
    let shadow = FOUND.with(|f| {
        let f = f.borrow();
        let (a, n, at, shadow) = f.get(found_at(address, len))?;
        ((*a, *n, *at) == (address, len, changed)).then(|| shadow.upgrade()).flatten()
    })?;
    // Whoever takes the map to let a copy go that nobody holds finds it held
    // now, or had counted before: then it is not handed out.
    std::sync::atomic::fence(Ordering::SeqCst);
    (stamp(address, len) == Some(changed)).then_some(shadow)
}

/// Remembers an answer given while `changed` was the count.
fn remember(address: u64, len: u64, changed: Option<(u64, u64)>, shadow: &Arc<Shadow>) {
    let Some(changed) = changed else {
        return;
    };
    FOUND.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            f.resize_with(FOUND_MOST, || (0, 0, (0, 0), std::sync::Weak::new()));
        }
        f[found_at(address, len)] = (address, len, changed, Arc::downgrade(shadow));
    });
}

thread_local! {
    /// Active scoped `HELD` nesting depth on non-translating worker threads
    /// (e.g. `victory-views-*` / `victory-aside` during `heap_buffer_pass`).
    static HELD_SCOPED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Runs `f` with [`HELD`] caching enabled on the current thread and releases
/// any held copies immediately on exit so no idle windows are retained.
pub(crate) fn with_held_scope<R>(f: impl FnOnce() -> R) -> R {
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            let release = HELD_SCOPED.with(|c| {
                let n = c.get().saturating_sub(1);
                c.set(n);
                n == 0
            });
            if release && !self.0 {
                let_go_held();
            }
        }
    }
    let was_translating = crate::list::thin::translating();
    HELD_SCOPED.with(|c| c.set(c.get() + 1));
    let _guard = Guard(was_translating);
    f()
}

/// Whether this thread keeps held copies (`VICTORY_FOUND_HELD`, on): always on
/// translating threads, and temporarily inside [`with_held_scope`].
#[inline]
fn held_here() -> bool {
    (crate::list::thin::translating() || HELD_SCOPED.with(|c| c.get() > 0))
        && crate::toggled!("VICTORY_FOUND_HELD")
}

/// Answers a translating thread keeps for [`HELD_FRAMES`] frames at most:
/// all of them go when that many frames have begun since the first, when
/// [`HELD_ROUND`] moves, and when the thread has had nothing to do for a
/// while ([`let_go_held`]).
const HELD_FRAMES: u64 = 16;

/// Moved when copies held by translating threads must go at their next
/// lookup ([`let_go_held_everywhere`]).
static HELD_ROUND: AtomicU64 = AtomicU64::new(0);

/// Moved whenever a window of [`LOOSE`] is taken out of it: a window a thread
/// holds ([`HeldFound`]) is the one its ask finds while this stays.
static LOOSE_GONE: AtomicU64 = AtomicU64::new(0);

/// An ask (address, bytes), the counts it was answered at ([`stamp`]),
/// [`LOOSE_GONE`] then for a window outside buffers ([`HELD_BUFFER`] for a
/// buffer's copy), and the copy itself while it is not lent out
/// ([`find_with`]).
#[derive(Default)]
struct HeldFound {
    address: u64,
    len: u64,
    at: (u64, u64),
    gone: u64,
    shadow: Option<Arc<Shadow>>,
}

/// [`HeldFound::gone`] of a buffer's copy.
const HELD_BUFFER: u64 = u64::MAX;

/// [`Recent`] with the copy held.
struct HeldRecent {
    start: u64,
    reach: u64,
    end: u64,
    at: (u64, u64),
    shadow: Option<Arc<Shadow>>,
}

#[derive(Default)]
struct Held {
    /// The frame the answers began in, and [`HELD_ROUND`] then.
    frame: u64,
    round: u64,
    found: Vec<HeldFound>,
    recent: [Option<HeldRecent>; 8],
    next: usize,
    /// Something was kept since the last [`Held::clear`].
    kept: bool,
    /// Since the last count into [`HELD_COUNTS`]: answers lent, answers
    /// handed out as new references, lookups through the maps.
    counts: [u64; 3],
}

thread_local! {
    /// What a translating thread found: [`FOUND`] and [`RECENT`] with the
    /// copies held instead of weak references to them. Twelve threads
    /// upgraded the weak references of the same few copies, one shared count
    /// each, at every lookup, and cloned [`RECENT`]'s (a weak count): in a
    /// profile while driving, those counts and the maps' locks were a tenth
    /// of the translating threads' time. A held copy is lent to the caller
    /// ([`find_with`]) without touching its count; its stamps say whether it
    /// is still what the ask finds, as they did. A copy held here is not let
    /// go ([`let_go_idle`] sees it held): hence the answers go every
    /// [`HELD_FRAMES`] frames.
    static HELD: std::cell::RefCell<Held> = std::cell::RefCell::new(Held::default());
}

/// Lent, handed out, looked up ([`Held::counts`]), since the last line.
static HELD_COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

impl Held {
    /// Lets go of every answer if they are too old or [`HELD_ROUND`] moved.
    #[inline]
    fn fresh(&mut self) {
        let frame = crate::frame::current();
        let round = HELD_ROUND.load(Ordering::Relaxed);
        if self.round != round || frame.wrapping_sub(self.frame) >= HELD_FRAMES {
            self.clear();
            self.frame = frame;
            self.round = round;
        }
    }

    #[cold]
    #[inline(never)]
    fn clear(&mut self) {
        if !std::mem::take(&mut self.kept) {
            return;
        }
        // (Kept allocated: the next frame fills it again.)
        for f in &mut self.found {
            f.shadow = None;
        }
        self.recent = Default::default();
    }

    fn count(&mut self, which: usize) {
        self.counts[which] += 1;
        if self.counts.iter().sum::<u64>() >= 4096 {
            for (total, n) in HELD_COUNTS.iter().zip(&mut self.counts) {
                total.fetch_add(std::mem::take(n), Ordering::Relaxed);
            }
        }
    }

    /// The answer kept for an ask, if it still holds: where it is (an entry
    /// of `found`, or of `recent` past [`FOUND_MOST`]) and the copy, taken
    /// out (the caller puts it back, [`Held::put_back`]).
    fn take(&mut self, address: u64, len: u64, any: bool) -> Option<(usize, Arc<Shadow>)> {
        self.fresh();
        let end = address.checked_add(len.max(1))?;
        let i = found_at(address, len);
        if let Some(f) = self.found.get_mut(i)
            && f.address == address
            && f.len == len
            && f.shadow.is_some()
            && stamp(address, len) == Some(f.at)
        {
            if f.gone == HELD_BUFFER {
                return Some((i, f.shadow.take()?));
            }
            // A window: none went since, and the ask takes the one its range
            // names (not [`find_any`]'s choice among several).
            if f.gone == LOOSE_GONE.load(Ordering::SeqCst) && !(any && fine() && len > 1) {
                let shadow = f.shadow.take()?;
                noted(&shadow, address, end, len <= 1);
                return Some((i, shadow));
            }
        }
        let k = self.recent.iter().position(|r| {
            r.as_ref().is_some_and(|r| r.shadow.is_some() && r.start <= address && address < r.reach && end <= r.end)
        })?;
        let r = self.recent[k].as_mut()?;
        if stamp(r.start, r.reach - r.start) != Some(r.at) {
            return None;
        }
        Some((FOUND_MOST + k, r.shadow.take()?))
    }

    /// Puts back the copy [`Held::take`] took from `at` for the same ask, if
    /// nothing was kept there meanwhile.
    fn put_back(&mut self, at: usize, address: u64, len: u64, shadow: Arc<Shadow>) {
        match at.checked_sub(FOUND_MOST) {
            None => {
                if let Some(f) = self.found.get_mut(at)
                    && f.address == address
                    && f.len == len
                    && f.shadow.is_none()
                {
                    f.shadow = Some(shadow);
                }
            }
            Some(k) => {
                if let Some(Some(r)) = self.recent.get_mut(k)
                    && r.shadow.is_none()
                {
                    r.shadow = Some(shadow);
                }
            }
        }
    }

    /// Keeps an answer given while `at` (and `gone`) were the counts.
    fn remember(&mut self, address: u64, len: u64, at: Option<(u64, u64)>, gone: u64, shadow: &Arc<Shadow>) {
        let Some(at) = at else {
            return;
        };
        self.fresh();
        if self.found.is_empty() {
            self.found.resize_with(FOUND_MOST, HeldFound::default);
        }
        self.kept = true;
        let f = &mut self.found[found_at(address, len)];
        // The same copy again: no new reference.
        let shadow = match f.shadow.take() {
            Some(held) if Arc::ptr_eq(&held, shadow) => held,
            _ => shadow.clone(),
        };
        *f = HeldFound { address, len, at, gone, shadow: Some(shadow) };
    }

    /// [`remember_recent`] for this thread's held answers.
    fn remember_recent(&mut self, start: u64, reach: u64, end: u64, at: (u64, u64), shadow: &Arc<Shadow>) {
        self.fresh();
        self.kept = true;
        let renewed = HeldRecent { start, reach, end, at, shadow: Some(shadow.clone()) };
        if let Some(slot) = self.recent.iter_mut().find(|r| r.as_ref().is_some_and(|r| r.start == start)) {
            *slot = Some(renewed);
            return;
        }
        let next = self.next;
        self.recent[next] = Some(renewed);
        self.next = (next + 1) % self.recent.len();
    }
}

/// Copies this translating thread holds go now (it has had nothing to do for
/// a while: what it holds must not keep windows from going).
pub(crate) fn let_go_held() {
    let _ = HELD.try_with(|h| {
        if let Ok(mut h) = h.try_borrow_mut() {
            h.clear();
        }
    });
}

/// Whether this thread translates lists without holding what it finds
/// (`VICTORY_FOUND_HELD` turned off while running): what it held goes.
fn translating_held_left() -> bool {
    crate::list::thin::translating()
}

/// Copies every translating thread holds go at its next lookup (memory is
/// short, or title memory in place is let go).
pub(crate) fn let_go_held_everywhere() {
    HELD_ROUND.fetch_add(1, Ordering::Relaxed);
}

/// For the line of the translating threads, per frame: lookups answered by
/// a copy held and lent, by a new reference to a held copy, and through the
/// maps.
pub(crate) fn held_line(frames: f64) -> String {
    let [lent, handed, looked] = [0, 1, 2].map(|i| HELD_COUNTS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    format!("copies found held (VICTORY_FOUND_HELD): {lent:.0} lent, {handed:.0} handed out, {looked:.0} looked up")
}

fn buffers_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<(u64, usize), Entry>> {
    if crate::list::thin::translating()
        && let Ok(map) = BUFFERS.try_read()
    {
        return map;
    }
    let _wait = crate::list::thin::timed(crate::list::thin::Cost::Lock);
    BUFFERS.read().unwrap_or_else(|e| e.into_inner())
}

/// A title buffer exists at `start` (`len` bytes).
pub(crate) fn register(resource: usize, start: u64, len: u64) {
    let mut map = buffers();
    changed(start, start + len);
    map.insert(
        (start, resource),
        Entry {
            end: start + len,
            shadow: None,
        },
    );
}

/// The title released it; lists that still hold its copy keep it alive.
pub(crate) fn unregister(resource: usize, start: u64) {
    let mut map = buffers();
    if let Some(end) = map.get(&(start, resource)).map(|e| e.end) {
        changed(start, end);
    }
    map.remove(&(start, resource));
}

/// The title buffer holding `address`, as (start, length), without making
/// its copy (diagnostics: which buffer a dropped program's root view names).
#[cfg(feature = "diagnostics")]
pub(crate) fn extent(address: u64) -> Option<(u64, u64)> {
    buffers_read()
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end > address)
        .map(|(k, e)| (k.0, e.end - k.0))
}

/// Title memory `[at, at + len)` is about to show something else or be
/// given up: what is in place there (`crate::inplace`) is taken out of the
/// tables, so that the next ask makes a copy or opens the memory anew, and
/// goes when no list and no slot holds it any more. Returns how many.
pub(crate) fn in_place_let_go(at: u64, len: u64) -> u64 {
    let end = at.saturating_add(len);
    let mut gone: Vec<Arc<Shadow>> = Vec::new();
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        // Every window over the range, however long, by its own key; then
        // under all its keys (its aliases, `window_reuse`, lie at its start).
        let reach = LONGEST_WINDOW.load(Ordering::Relaxed).max(WINDOW);
        let hit: Vec<&Arc<Shadow>> = map
            .range((at.saturating_sub(reach), 0)..(end, 0))
            .filter(|(key, shadow)| shadow.place.is_some() && own_key(key, shadow) && key.0 + key.1 > at)
            .map(|(_, shadow)| shadow)
            .collect();
        let keys: Vec<(u64, u64)> = hit.into_iter().flat_map(|shadow| keys_of(&map, shadow)).collect();
        if !keys.is_empty() {
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
            LOOSE_GONE.fetch_add(1, Ordering::SeqCst);
        }
        let mut seen = std::collections::HashSet::new();
        for key in keys {
            if let Some(shadow) = map.remove(&key)
                && seen.insert(Arc::as_ptr(&shadow) as usize)
            {
                gone.push(shadow);
            }
        }
    }
    {
        // As `lookup` finds a buffer: among the 256 that start below.
        let mut map = buffers();
        for (key, entry) in map.range_mut(..(end, 0)).rev().take(256) {
            if entry.end > at && entry.shadow.as_ref().is_some_and(|s| s.place.is_some()) {
                changed(key.0, entry.end);
                gone.extend(entry.shadow.take());
            }
        }
    }
    let n = gone.len() as u64;
    if n > 0 {
        // What translating threads hold of it goes at their next lookup: the
        // memory is about to be given up.
        let_go_held_everywhere();
    }
    for shadow in gone {
        crate::host::retire(shadow);
    }
    n
}

/// For the in-place census (`crate::inplace`): the title buffers (start,
/// bytes, false) and the windows outside buffers that have a copy (start,
/// bytes, true).
pub(crate) fn spans() -> Vec<(u64, u64, bool)> {
    let mut spans: Vec<(u64, u64, bool)> = buffers_read().iter().map(|(key, entry)| (key.0, entry.end - key.0, false)).collect();
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    spans.extend(loose.iter().filter(|(key, s)| own_key(key, s)).map(|(&(start, len), _)| (start, len, true)));
    spans
}

/// The copy of the innermost title buffer holding `[address, address +
/// len)`, made on first use. A `len` of 0 or 1 is an ask without a length
/// (a root view: the caller reads on to the copy's end).
pub(crate) fn find(address: u64, len: u64) -> Option<Arc<Shadow>> {
    lookup(address, len, false)
}

/// As [`find`], for an ask that is done with the copy when its list has
/// run (a draw's vertex and index buffers, indirect arguments): outside
/// buffer objects it takes a window that is there already and holds the
/// range ([`holder`]), and makes one of its own only if none does.
///
/// [`find`] names a window by the ask alone, which a descriptor slot needs
/// (the slot shows the window its view found when it was made, and the
/// pass that brings it up to date must find the same one). A draw needs no
/// such thing: it binds the copy it found and brings that copy up to date.
/// Named by the ask alone, every draw's range was a window of its own
/// wherever the windows are cut finer than 4 MiB: draws that bind
/// different ranges of the same memory then each copied their range, and
/// windows nothing asked for again for ten seconds were let go and made
/// (and copied) anew. Run 71, on a 256 KiB grid: 350 MB copied per frame
/// against 120 MB, 7,087 write-watch askings against 2,600, and 5,263
/// windows (4.5 GB) let go in two minutes against 393 in a whole run.
pub(crate) fn find_any(address: u64, len: u64) -> Option<Arc<Shadow>> {
    // With whole windows (the default) there is one window to a cell and
    // nothing to choose: exactly `find`.
    if !fine() {
        return find(address, len);
    }
    lookup(address, len, true)
}

/// Whether a copy other than `copy` lies over title memory `[from, to)`: a
/// title buffer's copy or a window, as the tables hold them now (as
/// [`in_place_let_go`] looks: among the 256 buffers that start below `to`).
/// `crate::cardall` leaves shaders' writes on the card only where one copy
/// holds the memory: another would neither see them nor have them landed.
pub(crate) fn others_over(copy: &Arc<Shadow>, from: u64, to: u64) -> bool {
    let other = |s: &Arc<Shadow>| !Arc::ptr_eq(s, copy);
    if buffers_read().range(..(to, 0)).rev().take(256).any(|(_, e)| e.end > from && e.shadow.as_ref().is_some_and(other)) {
        return true;
    }
    let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    let reach = LONGEST_WINDOW.load(Ordering::Relaxed).max(WINDOW);
    map.range((from.saturating_sub(reach), 0)..(to, 0)).any(|(key, s)| key.0 + key.1 > from && other(s))
}

/// The copy [`find`] gives for a range inside a title buffer, if it was made.
pub(crate) fn peek(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let end = address.checked_add(len.max(1))?;
    buffers_read().range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end).and_then(|(_, e)| e.shadow.clone())
}

/// The title buffer [`peek`] looks in for `[address, address + len)`: its
/// first byte, its bytes, and whether it is title memory in place now
/// (`crate::inplace::copied_into`).
pub(crate) fn buffer_at(address: u64, len: u64) -> Option<(u64, u64, bool)> {
    let end = address.checked_add(len.max(1))?;
    buffers_read()
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end >= end)
        .map(|(k, e)| (k.0, e.end - k.0, e.shadow.as_ref().is_some_and(|s| s.place.is_some())))
}

/// [`find`], with `f` given the copy instead of a new reference to it: on a
/// translating thread, a copy it holds ([`HELD`]) is lent without touching
/// the count every thread shares.
pub(crate) fn find_with<T>(address: u64, len: u64, f: impl FnOnce(&Arc<Shadow>) -> T) -> Option<T> {
    if quick_find() && held_here() {
        let taken = HELD.with(|h| h.borrow_mut().take(address, len, false));
        if let Some((at, shadow)) = taken {
            // (Lent out of the table: `f` may look up more, and keep more.)
            let out = f(&shadow);
            HELD.with(|h| {
                let mut h = h.borrow_mut();
                h.put_back(at, address, len, shadow);
                h.count(0);
            });
            return Some(out);
        }
    }
    lookup_slow(address, len, false).map(|shadow| f(&shadow))
}

fn lookup(address: u64, len: u64, any: bool) -> Option<Arc<Shadow>> {
    if quick_find() && held_here() {
        let handed = HELD.with(|h| {
            let mut h = h.borrow_mut();
            let (at, shadow) = h.take(address, len, any)?;
            let out = shadow.clone();
            h.put_back(at, address, len, shadow);
            h.count(1);
            Some(out)
        });
        if handed.is_some() {
            return handed;
        }
    }
    lookup_slow(address, len, any)
}

/// [`lookup`] through the maps, after what this thread remembers.
fn lookup_slow(address: u64, len: u64, any: bool) -> Option<Arc<Shadow>> {
    let quick = quick_find();
    let held = quick && held_here();
    if held {
        HELD.with(|h| h.borrow_mut().count(2));
    } else if translating_held_left() {
        let_go_held();
    }
    if quick && !held && let Some(shadow) = found(address, len) {
        return Some(shadow);
    }
    let end = address.checked_add(len.max(1))?;
    if quick && !held && let Some(shadow) = recent(address, end) {
        return Some(shadow);
    }
    let (key, entry_end) = {
        let map = buffers_read();
        match map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end) {
            // The copy is made already (nearly always).
            Some((key, Entry { shadow: Some(shadow), end: entry_end })) => {
                if quick {
                    // (Nobody changes the map while this lock is held.)
                    if held {
                        HELD.with(|h| h.borrow_mut().remember(address, len, stamp(address, len), HELD_BUFFER, shadow));
                    } else {
                        remember(address, len, stamp(address, len), shadow);
                    }
                    // Where every ask finds this buffer: up to the next
                    // buffer's start (none sharing its start), within it.
                    let mut after = map.range(*key..);
                    after.next();
                    let reach = match after.next() {
                        Some((next, _)) if next.0 == key.0 => None,
                        Some((next, _)) => Some(next.0.min(*entry_end)),
                        None => Some(*entry_end),
                    };
                    if let Some(reach) = reach {
                        if held {
                            if let Some(at) = stamp(key.0, reach - key.0).filter(|_| recent_on() && reach > key.0) {
                                HELD.with(|h| h.borrow_mut().remember_recent(key.0, reach, *entry_end, at, shadow));
                            }
                        } else {
                            remember_recent(key.0, reach, *entry_end, shadow);
                        }
                    }
                }
                return Some(shadow.clone());
            }
            Some((key, entry)) => (*key, entry.end),
            None => {
                // (Counted under the lock: no buffer holds the range now.)
                let at = stamp(address, len);
                drop(map);
                if held {
                    return loose_held(address, end, len, any, at);
                }
                return loose(address, end, len <= 1, any);
            }
        }
    };
    // Build the host buffer OUTSIDE `BUFFERS.write()` so D3D12 resource creation
    // and residency waits (0.5-2.2 ms) never stall all 12 concurrent command
    // translator threads reading `BUFFERS`. If another thread races and installs
    // the shadow first (or unregisters the entry), our unused `Shadow` drops
    // cleanly outside the lock.
    let buf_len = entry_end - key.0;
    // Rounded up so that views ending in the buffer's last 256 bytes fit.
    // Shaders write some buffers (unordered access), so not upload memory.
    let size = buf_len.next_multiple_of(1 << 16);
    // In place, if asked for and the memory can be opened
    // (`crate::inplace::place_for`): the buffer is the title's own
    // memory. Not the big ones `cards` puts in the card's memory: those
    // are read too often to stay in the PC's.
    let big = cards() && (size >= card_limits().0 || card_all());
    // Renderer port 1 (`crate::port`, `VICTORY_PORT_CONSTANTS=1`): the
    // title's 32-bit graphics heap in place, big or not.
    let made: Arc<Shadow> = if let Some(placed) = crate::port::place_for(key.0, buf_len, false) {
        Arc::new(Shadow::placed(placed, key.0, buf_len, false, false))
    } else if !big && let Some(placed) = crate::inplace::place_for(key.0, buf_len, false) {
        Arc::new(Shadow::placed(placed, key.0, buf_len, false, crate::inplace::tells()))
    } else {
        let _made = crate::list::thin::timed(crate::list::thin::Cost::Buffer);
        let made_by = host()?;
        let shared = || {
            // A let-go buffer of the same size, zeroed, if the pool holds one
            // ([`pool_kinds`]); else a new one.
            let (buffer, data) = match window_pool_take(PoolKind::Buffer, size) {
                Some(pooled) => pooled,
                None => made_by.shared_buffer_as(size, crate::host::SharedFor::Buffer)?,
            };
            crate::host::name(&buffer, || format!("title buffer {:#x}+{buf_len:#x}", key.0));
            Some((buffer, data))
        };
        // With `card_side_plain`, a big one's CPU side is plain memory if it
        // gets a card side; one that gets none is read by shaders, and is a
        // shared buffer as ever.
        let side_made = if big && card_side_plain() { None } else { Some(shared()?) };
        // A big one, with `cards`: shaders get a buffer in the card's own
        // memory, and the one just made is the CPU's side.
        let (buffer, data, card) = match card_for(size) {
            Some(on_card) => {
                crate::host::name(&on_card, || format!("title buffer {:#x}+{buf_len:#x} on the card", key.0));
                tracing::info!(
                    start = format_args!("{:#x}", key.0),
                    len = buf_len,
                    "a buffer's host copy is in the card's memory"
                );
                let (staging, plain, data) = match side_made {
                    Some((buffer, data)) => (Some(buffer), None, data),
                    None => match PlainSide::new(size) {
                        Some(side) => {
                            let data = side.at as *mut u8;
                            (None, Some(side), data)
                        }
                        None => match shared() {
                            Some((buffer, data)) => (Some(buffer), None, data),
                            None => {
                                // (`card_for` counted it.)
                                CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
                                return None;
                            }
                        },
                    },
                };
                let card = Card {
                    staging,
                    plain,
                    own: None,
                    before: Mutex::default(),
                    dirty: Mutex::default(),
                    sent: Mutex::default(),
                    touched: Default::default(),
                    size,
                    offset: 0,
                };
                (on_card, data, Some(card))
            }
            None => {
                let (buffer, data) = match side_made {
                    Some(made) => made,
                    None => shared()?,
                };
                (buffer, data, None)
            }
        };
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        if buf_len >= 16 << 20 {
            tracing::info!(
                start = format_args!("{:#x}", key.0),
                len = buf_len,
                "large buffer copied to the host"
            );
        } else {
            tracing::debug!(
                start = format_args!("{:#x}", key.0),
                len = buf_len,
                "buffer copied to the host"
            );
        }
        let mut shadow = Shadow::new(buffer, data, gpu, key.0, buf_len);
        shadow.card = card;
        // (Its buffer to the pool when it goes, with `pool_kinds`; not one
        // with a card side.)
        shadow.pool = PoolKind::Buffer;
        Arc::new(shadow)
    };
    let (winner, inserted_card) = {
        let mut map = buffers();
        let Some(entry) = map.get_mut(&key) else {
            drop(map);
            drop(made);
            return loose(address, end, len <= 1, any);
        };
        if let Some(existing) = &entry.shadow {
            (existing.clone(), false)
        } else {
            changed(key.0, entry.end);
            let has_card = made.card.is_some();
            entry.shadow = Some(made.clone());
            (made, has_card)
        }
    };
    if inserted_card {
        CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&winner));
    }
    Some(winner)
}

/// Titles also use memory outside any buffer object as GPU memory (
/// the title's interface vertices, from its own allocator). Such memory
/// gets copies of the aligned windows it touches.
/// A window nothing names any more is let go ([`let_go_idle`]).
/// shortcut: a window is 4 MiB however little of it is read (the memory
/// line says how much was ever asked for, and how much was ever copied);
/// [`window`] cuts the windows of asks that give a length on a finer grid.
const WINDOW: u64 = 4 << 20;

/// The grid the windows of asks with a length are cut on, in bytes: 4 MiB
/// unless `VICTORY_WINDOW_KB` names a smaller power of two (64 at least).
/// A window is the PC's memory, all of it, however little of it is read:
/// 803 windows held 3.3 GB in run 60's gameplay, and all that was ever
/// asked for in them lay within 1.6 GB. On a grid of 1 MiB or 256 KiB a
/// window ends nearer to what is read. An ask without a length keeps the
/// 4 MiB grid whatever is set: a root view reads from its address to its
/// window's end, and mesh streams bound that way reach megabytes.
/// shortcut: the default stays 4 MiB until a run with the memory line's
/// window counts has shown what the finer grids give; the same memory
/// asked for with different ranges then lies in more than one window.
fn window() -> u64 {
    static GRID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| {
        let kb = std::env::var("VICTORY_WINDOW_KB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        grid(kb)
    })
}

/// The window grid in bytes for a setting in KiB: a power of two from
/// 64 KiB to 4 MiB, 4 MiB for anything else.
fn grid(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb.is_power_of_two() && (64..=4096).contains(&kb) => kb << 10,
        _ => WINDOW,
    }
}

/// The window (start, bytes) of title memory for an ask of `[address,
/// end)` on a grid of `grid` bytes.
fn window_of(address: u64, end: u64, grid: u64) -> (u64, u64) {
    let start = address & !(grid - 1);
    (start, end.next_multiple_of(grid) - start)
}

/// Whether the window of an ask without a length begins at the ask instead
/// of at the 4 MiB line below it. Such an ask (a root view) reads from its
/// address to the end of its 4 MiB cell; what lies below the lowest
/// address ever asked for in the cell is memory the host zeroed and nothing
/// reads (513 of run 65's 782 windows were asked for that way, 2,052 MB;
/// of all windows' 3,236 MB, 1,988 MB were ever copied). With this on, the
/// window is the cell's tail from the ask's step on ([`TAIL_STEP`]); an ask
/// lower in the cell later makes a longer tail, which every ask from then
/// on takes, and the shorter one goes when nothing holds it any more.
/// shortcut: off unless `VICTORY_WINDOW_TAILS=1`. A longer tail is another
/// host buffer than the shorter one: what was bound to the shorter stays
/// right only because every list brings up to date the copy it bound
/// (`draw.rs` keeps a root view's copy with its slot). It pays only
/// together with `VICTORY_WINDOW_KB` below 4096: on the 4 MiB grid an ask
/// with a length in the same cell makes the whole cell's window, and the
/// tail is that.
fn tails() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_TAILS").is_some_and(|v| v == "1"))
}

/// Tails begin on multiples of this. A longer tail is a new host buffer,
/// filled from title memory from its first byte to its last: begun on the
/// 64 KiB page of each ask, a cell whose asks came from the top down made
/// up to 63 of them, one after the other (part of run 71's copies). On
/// this step it is 15 at most, and a tail holds up to 192 KiB it did not
/// need.
const TAIL_STEP: u64 = 256 << 10;

/// The window (start, bytes) a tail ask at `address` makes: from the ask's
/// step ([`TAIL_STEP`]) to the end of its 4 MiB cell.
fn tail_of(address: u64, end: u64) -> (u64, u64) {
    let (cell, len) = window_of(address, end, WINDOW);
    let start = address & !(TAIL_STEP - 1);
    (start, cell + len - start)
}

/// Of `windows` (start, bytes), the one an ask of `[address, end)` that
/// may take any window takes ([`find_any`]): the longest that holds the
/// whole range.
fn holder(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    windows
        .filter(|&(start, bytes)| start <= address && start + bytes >= end)
        .max_by_key(|&(start, bytes)| (bytes, std::cmp::Reverse(start)))
}

/// Whether windows may be smaller than their 4 MiB cell (a finer grid, or
/// tails): only then is there more than one window to choose from.
fn fine() -> bool {
    tails() || window() < WINDOW
}

/// For the memory line: the bytes of title memory the windows alive lie
/// over (each byte once), beside the windows' own bytes in
/// [`memory`]: the difference is memory that is in more than one window,
/// which is copied once for each.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_cover() -> u64 {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    cover(loose.iter().filter(|(key, s)| own_key(key, s)).map(|(key, _)| *key))
}

/// The bytes `windows` (start, bytes; in order of start) lie over, each
/// byte once.
#[cfg_attr(not(any(test, feature = "diagnostics")), allow(dead_code))]
fn cover(windows: impl Iterator<Item = (u64, u64)>) -> u64 {
    let (mut covered, mut reached) = (0, 0);
    for (start, bytes) in windows {
        let end = start + bytes;
        if end > reached {
            covered += end - start.max(reached);
            reached = end;
        }
    }
    covered
}

/// Of `windows` (start, bytes; in order), the longest tail a tail ask at
/// `address` can take: the first that begins in the ask's cell at or below
/// the ask's page and ends where the cell ends.
fn longest_tail(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    let (cell, len) = window_of(address, end, WINDOW);
    let step = address & !(TAIL_STEP - 1);
    windows
        .filter(|&(start, bytes)| start >= cell && start <= step && start + bytes == cell + len)
        .min()
}

/// Whether `[address, address + len)` lies in one title buffer.
pub(crate) fn in_buffer(address: u64, len: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(len)?;
    let map = buffers_read();
    let found = map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end);
    found.map(|(k, e)| (k.0, e.end - k.0))
}

/// Whether a title buffer of at most `most` bytes lies in `[address, address
/// + len)`, all of it or in part.
pub(crate) fn small_buffer_in(address: u64, len: u64, most: u64) -> bool {
    let map = buffers_read();
    map.range((address.saturating_sub(most), 0)..(address + len, 0))
        .any(|(key, entry)| entry.end > address && entry.end - key.0 <= most)
}

/// A copy of the memory `[start, start + len)` (an arena of
/// [`crate::memory`]'s, its directory, title memory around a small buffer)
/// for the programs that find memory by address, on the card: the structures
/// rays are traced through, read with every step of every ray.
///
/// What shaders write there by address is not brought back, so the copy is
/// the only place that has it. The CPU's side holds the bytes as they were
/// last taken, and only dwords that changed since go up.
/// Shared card-memory cap and usage for [`by_address`] and [`by_address_in`].
fn by_address_budget(host: &crate::host::Host, len: u64) -> Option<&'static AtomicU64> {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static USED: AtomicU64 = AtomicU64::new(0);
    let most = *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_MEMORY_CARD_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        mb.unwrap_or(4096) << 20
    });
    let room = host.video_memory().is_none_or(|[budget, used, ..]| used + len < budget / 100 * by_address_share());
    if room && USED.fetch_add(len, Ordering::Relaxed) + len <= most {
        Some(&USED)
    } else {
        if room {
            USED.fetch_sub(len, Ordering::Relaxed);
        }
        None
    }
}

pub(crate) fn by_address(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    // At most so much on the card's own memory (4 GiB unless
    // `VICTORY_MEMORY_CARD_MB` says otherwise), and while it has room; past
    // that the side shaders see is in the PC's memory.
    // (With `card_side_plain` the CPU's side is plain memory.)
    let plain = if card_side_plain() { PlainSide::new(len) } else { None };
    let (staging, data) = match &plain {
        Some(side) => (None, side.at as *mut u8),
        None => {
            let (staging, data) = host.shared_buffer_as(len, crate::host::SharedFor::ByAddress)?;
            (Some(staging), data)
        }
    };
    let on_card = by_address_budget(host, len).and_then(|used| {
        host.uav_buffer(len).or_else(|| {
            used.fetch_sub(len, Ordering::Relaxed);
            None
        })
    });
    let buffer = match on_card {
        Some(buffer) => {
            BY_ADDRESS_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
            buffer
        }
        None => {
            let buffer = host.shared_buffer_as(len, crate::host::SharedFor::ByAddress)?.0;
            BY_ADDRESS_PC_BYTES.fetch_add(len, Ordering::Relaxed);
            buffer
        }
    };
    if let Some(staging) = &staging {
        crate::host::name(staging, || format!("title memory {start:#x}+{len:#x} by address, the CPU's side"));
    }
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} by address"));
    // (Counted down with the windows' on the card when it goes.)
    WINDOW_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.changes_only.store(true, Ordering::Relaxed);
    shadow.card = Some(Card {
        staging,
        plain,
        own: None,
        before: Mutex::default(),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        size: len,
        offset: 0,
    });
    let shadow = Arc::new(shadow);
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&shadow));
    Some(shadow)
}

/// [`by_address`] backed by a tile-mapped slice `[offset, offset + len)` of a
/// shared reserved BVH arena buffer on the card: all arenas mapped into the
/// same reserved resource share a single descriptor heap slot so wave lanes
/// never diverge into multi-iteration non-uniform descriptor waterfalls.
pub(crate) fn by_address_in(
    start: u64,
    len: u64,
    reserved: ID3D12Resource,
    offset: u64,
) -> Option<(Arc<Shadow>, windows::Win32::Graphics::Direct3D12::ID3D12Heap)> {
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    let used = by_address_budget(host, len)?;
    let Some(heap) = host.map_buffer_tiles(&reserved, offset, len) else {
        used.fetch_sub(len, Ordering::Relaxed);
        return None;
    };
    // Without a staging buffer ([`arena_staging`]) the CPU's side is the
    // arena itself, memory of ours that lives as long as the process.
    let (staging, data, own) = if arena_staging() {
        let Some((staging, data)) = host.shared_buffer_as(len, crate::host::SharedFor::ByAddress) else {
            used.fetch_sub(len, Ordering::Relaxed);
            return None;
        };
        crate::host::name(&staging, || format!("title memory {start:#x}+{len:#x} in arena pool, the CPU's side"));
        (Some(staging), data, None)
    } else {
        let pages = OwnPages {
            taken: vec![false; (len as usize).div_ceil(PAGE)],
            ..Default::default()
        };
        (None, start as *mut u8, Some(OwnSide(Mutex::new(pages))))
    };
    BY_ADDRESS_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
    WINDOW_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
    // SAFETY: live reserved buffer, in-bounds offset.
    let gpu = unsafe { reserved.GetGPUVirtualAddress() } + offset;
    let mut shadow = Shadow::new(reserved, data, gpu, start, len);
    shadow.window = true;
    shadow.changes_only.store(true, Ordering::Relaxed);
    shadow.card = Some(Card {
        staging,
        plain: None,
        own,
        before: Mutex::default(),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        size: len,
        offset,
    });
    let shadow = Arc::new(shadow);
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&shadow));
    Some((shadow, heap))
}

/// Copies of title memory outside buffers, by (start, length). A window
/// stands under its own (start, length) and, with [`window_reuse`], under
/// the keys of shorter asks from the same start that it holds (aliases).
static LOOSE: std::sync::RwLock<BTreeMap<(u64, u64), Arc<Shadow>>> = std::sync::RwLock::new(BTreeMap::new());

/// Whether an ask whose window is not there takes a longer window from the
/// same start that holds it, under its own key from then on, and a new
/// window lets go at once of the shorter ones from its start that nothing
/// holds (`VICTORY_WINDOW_REUSE`, on; `0`: every ask its own window, as
/// before). After Dolberth's neptune-dolberth-nvidia-8gb 99b231f ("Loose
/// window key aliasing and superseded reclamation", GPL-3.0-or-later), after
/// MKmajster 6aeb3733.
///
/// An ask across a 4 MiB line makes a window of 8 MiB; an ask inside the
/// first cell then made one of 4 MiB of the same memory, copied and
/// refreshed apart: 5,592 MB of windows lay over 4,732 MB of title memory
/// in play-20261128-034429, 3,204 over 2,860 in play-20261128-120507, and
/// every byte of it is the PC's memory (and its commit). Only windows from
/// the same start are shared: a view's offset in its window is then the
/// same as in a window of its own, so a structured view whose stride does
/// not divide 4 MiB stays on its elements (one in a window that starts 4
/// MiB lower would not, `exact`). The key is kept with the window so that
/// an ask finds the same window every time while it lives, as a descriptor
/// slot and the pass that brings it up to date need ([`find`]).
fn window_reuse() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_REUSE").is_none_or(|v| v != "0"))
}

/// Whether the buffers of windows let go are kept for new windows of the
/// same length instead of new buffers made (`VICTORY_WINDOW_POOL`, on; `0`:
/// each window a new buffer, as before), up to [`window_pool_most`].
///
/// Why: a window's buffer is 4 MiB of the PC's memory that the system makes,
/// zeroes, makes resident and maps for the card on the thread that asks for
/// it: 3,468 of them (13.9 GB zeroed) in 407 s of ab48-r11-profile-diag,
/// 1,072 inside the 239 frames over 50 ms of ab53-r13-all-1, nine (36 MiB)
/// in one frame of 57 ms there.
///
/// What keeps it right. A window's bytes that no refresh took read zeros as
/// before: the system's zeros in a new buffer, ours in a kept one. A kept
/// buffer is zeroed whole when it comes to the pool (on the thread that
/// lets go of objects, [`crate::host::later`], not the asking one), and
/// handed out only after that. Not proven instead: that the card reads only
/// bytes a refresh put there. A view in a heap the card reads without a
/// refresh step can see what lies in a window ([`Shadow::hand_ahead`], 2).
/// Which buffers: of a window that is a buffer of ours alone (no card side,
/// not in place, not in the card's mapped memory), and only when the copy
/// was its last holder ([`crate::host::references`] 1): no slot, list or
/// retirement names it any more, and the copy itself goes only after every
/// submission that may have named it has run ([`crate::host::retire`]).
/// The same length only: the buffer's width is the window's.
pub(crate) fn window_pool_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_POOL").is_none_or(|v| v != "0"))
}

/// The most bytes the pool of [`window_pool_on`] keeps
/// (`VICTORY_WINDOW_POOL_MB`, 64; said once). Sixteen windows of 4 MiB: the
/// long frames make 4-9 at once. It does not raise the peak of the PC's
/// memory where windows are made in numbers (the world loading): there the
/// pool is taken from as fast as it fills. Elsewhere it holds at most this
/// much more than before, for at most [`WINDOW_POOL_IDLE_MS`], and nothing
/// under memory pressure ([`window_pool_idle`]).
///
/// `0`: the pool's code runs, and keeps nothing: every give is turned away
/// as the pool is full (so the buffer is freed at the copy's drop, as with
/// the pool off), every take finds none, and nothing is made ahead
/// ([`window_pool_ahead`]). Round 16 A: a run with it tells a loss that
/// comes from the buffers being freed from one that comes from the pool's
/// code.
fn window_pool_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_WINDOW_POOL_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(64);
        tracing::info!(
            "windows' buffers let go (VICTORY_WINDOW_POOL={}): {}",
            u8::from(window_pool_on()),
            if !window_pool_on() {
                "freed, as before".into()
            } else if mb == 0 {
                "the pool's code on and nothing kept (VICTORY_WINDOW_POOL_MB=0): freed as with the pool off".to_string()
            } else {
                format!("kept zeroed for new windows of the same length, up to {mb} MB (VICTORY_WINDOW_POOL_MB), each at most 10 s")
            }
        );
        mb << 20
    })
}

/// How long a buffer stays in the pool unused before it is freed.
const WINDOW_POOL_IDLE_MS: u64 = 10_000;

/// A buffer of a window let go, zeroed: its mapping and length, and when it
/// came ([`crate::host::now_ms`]).
struct Pooled {
    buffer: ID3D12Resource,
    data: usize,
    len: u64,
    at: u64,
}
// SAFETY: a D3D12 resource (free-threaded) and the address of its mapping,
// which only the one that takes it out of the pool writes.
unsafe impl Send for Pooled {}

static WINDOW_POOL: Mutex<Vec<Pooled>> = Mutex::new(Vec::new());
/// Bytes in the pool and on their way there (being zeroed).
static WINDOW_POOL_BYTES: AtomicU64 = AtomicU64::new(0);
/// Since the start: windows' buffers taken from the pool, buffers given to
/// it, turned away as it was full, turned away as something else still held
/// them, freed idle or under pressure; microseconds of zeroing; windows'
/// buffers made ahead for it ([`window_pool_ahead`]).
static WINDOW_POOL_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const POOL_TAKEN: usize = 0;
const POOL_GIVEN: usize = 1;
const POOL_FULL: usize = 2;
const POOL_HELD: usize = 3;
const POOL_FREED: usize = 4;
const POOL_ZERO_US: usize = 5;
const POOL_AHEAD: usize = 6;

/// Who a copy's buffer is of, for the pool ([`window_pool_give`]): none
/// (not given), a window, a title buffer's copy, a view's own bytes
/// ([`exact`]). All three are the same kind of buffer
/// (`Host::shared_buffer_as`), so a buffer given by one may be taken by
/// another of the same width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PoolKind {
    None,
    Window,
    Buffer,
    View,
}

impl PoolKind {
    fn shared_for(self) -> crate::host::SharedFor {
        match self {
            PoolKind::Window => crate::host::SharedFor::Window,
            PoolKind::Buffer => crate::host::SharedFor::Buffer,
            PoolKind::View => crate::host::SharedFor::View,
            PoolKind::None => crate::host::SharedFor::Other,
        }
    }
}

/// Whether the pool of [`window_pool_on`] also keeps the buffers of title
/// buffers' copies and of views' own bytes ([`exact`]) let go, for new ones
/// of the same width (`VICTORY_WINDOW_POOL_KINDS`, on; `0`: windows only, as
/// in round 15). The same rules as windows': only a buffer of ours alone
/// (no card side), only when the copy was its last holder, zeroed before it
/// is taken again; at most [`POOL_KIND_MOST`] a buffer, so that one big
/// title buffer does not fill the pool. Round 16: 1.3 views' own bytes and
/// 1.5 title buffers made a long frame at the quick cuts, in 2.8 and 2.2 ms
/// (`scene-load-r15.md`, 2).
fn pool_kinds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = window_pool_on() && std::env::var_os("VICTORY_WINDOW_POOL_KINDS").is_none_or(|v| v != "0");
        tracing::info!(
            "title buffers' and views' own bytes' buffers let go (VICTORY_WINDOW_POOL_KINDS={}): {}",
            u8::from(on),
            if on { "kept with the windows' (up to 4 MiB each), for new ones of the same width" } else { "freed, as before" }
        );
        on
    })
}

/// The widest buffer of a title buffer or view the pool keeps.
const POOL_KIND_MOST: u64 = 4 << 20;

/// A zeroed buffer of `len` bytes from the pool for `kind`, if it has one
/// (a miss of a window's is noted for [`window_pool_ahead`]).
fn window_pool_take(kind: PoolKind, len: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if !window_pool_on() || (kind != PoolKind::Window && !pool_kinds()) {
        return None;
    }
    let mut pool = WINDOW_POOL.lock().unwrap_or_else(|e| e.into_inner());
    // The newest of that length (the others go idle first).
    let Some(at) = pool.iter().rposition(|p| p.len == len) else {
        drop(pool);
        if kind == PoolKind::Window {
            ahead_missed(len);
        }
        return None;
    };
    let p = pool.swap_remove(at);
    drop(pool);
    WINDOW_POOL_BYTES.fetch_sub(len, Ordering::Relaxed);
    if kind == PoolKind::Window {
        WINDOW_POOL_COUNTS[POOL_TAKEN].fetch_add(1, Ordering::Relaxed);
    }
    crate::host::made::pooled(kind.shared_for());
    Some((p.buffer, p.data as *mut u8))
}

/// A buffer of `len` bytes mapped at `data`, as its copy (of `kind`) goes:
/// to the pool, zeroed, if nothing else holds it and there is room.
fn window_pool_give(kind: PoolKind, buffer: &ID3D12Resource, data: *mut u8, len: u64) {
    if kind == PoolKind::None || (kind != PoolKind::Window && (!pool_kinds() || len > POOL_KIND_MOST)) {
        return;
    }
    if crate::host::references(buffer) != 1 {
        WINDOW_POOL_COUNTS[POOL_HELD].fetch_add(1, Ordering::Relaxed);
        return;
    }
    if WINDOW_POOL_BYTES.fetch_add(len, Ordering::Relaxed) + len > window_pool_most() {
        WINDOW_POOL_BYTES.fetch_sub(len, Ordering::Relaxed);
        WINDOW_POOL_COUNTS[POOL_FULL].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let p = Pooled { buffer: buffer.clone(), data: data as usize, len, at: 0 };
    crate::host::later(move || {
        let mut p = p;
        let began = std::time::Instant::now();
        // SAFETY: the buffer's own mapping of `len` bytes, which nothing
        // else names (the pool's reference is the only one).
        unsafe { (p.data as *mut u8).write_bytes(0, p.len as usize) };
        WINDOW_POOL_COUNTS[POOL_ZERO_US].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        p.at = crate::host::now_ms();
        WINDOW_POOL_COUNTS[POOL_GIVEN].fetch_add(1, Ordering::Relaxed);
        WINDOW_POOL.lock().unwrap_or_else(|e| e.into_inner()).push(p);
    });
}

/// Whether a kept thread makes windows' buffers for the pool ahead of the
/// asks (`VICTORY_WINDOW_POOL_AHEAD`, on; `0`: the pool holds only what was
/// let go, as in round 15; with `VICTORY_AB` on and off while the title
/// runs).
///
/// Why: the pool is supply-limited where it matters. At the quick cuts 3.2
/// windows a long frame are wanted, 1.2 come from the pool and 2.0 are made
/// on the thread that asks, 5.1 ms each (`scene-load-r15.md`, 2): what was let
/// go is taken as fast as it comes. Here a length the pool did not have
/// [`AHEAD_MISSES`] times in the last [`AHEAD_RECENT_MS`] (the world
/// streaming in) is made ahead on the thread [`ahead_fill`] until the pool
/// holds [`AHEAD_FLOOR`] of it, for the two lengths missed most, within
/// [`window_pool_most`] (`VICTORY_WINDOW_POOL_MB=0`: none) and not while the
/// PC's memory or the card's residency is pressed. What is not taken goes
/// idle as any pooled buffer ([`window_pool_idle`]). A buffer made so is
/// what a window's making makes (`Host::shared_buffer_as`: made by the
/// system, zeroed, resident and mapped for the card), counted as "windows
/// made ahead for the pool" in the copies line, not as windows.
fn window_pool_ahead() -> bool {
    window_pool_on() && crate::toggled!("VICTORY_WINDOW_POOL_AHEAD")
}

/// Misses of a length within [`AHEAD_RECENT_MS`] that have the pool fill it.
const AHEAD_MISSES: u32 = 2;
const AHEAD_RECENT_MS: u64 = 3_000;
/// Buffers of a missed length the pool is filled to.
const AHEAD_FLOOR: usize = 4;

/// Windows' lengths the pool did not have when asked, lately: the length,
/// misses, the last one's time ([`crate::host::now_ms`]).
static AHEAD_MISSED: Mutex<Vec<(u64, u32, u64)>> = Mutex::new(Vec::new());

/// Wakes [`ahead_fill`] at a miss.
static AHEAD_WAKE: (Mutex<bool>, std::sync::Condvar) = (Mutex::new(false), std::sync::Condvar::new());

/// The pool had no window's buffer of `len` bytes: noted, and the thread
/// that fills the pool woken (started the first time).
fn ahead_missed(len: u64) {
    if !window_pool_ahead() {
        return;
    }
    let now = crate::host::now_ms();
    note_miss(&mut AHEAD_MISSED.lock().unwrap_or_else(|e| e.into_inner()), len, now);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-window-pool".into()).spawn(ahead_fill);
    });
    *AHEAD_WAKE.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
    AHEAD_WAKE.1.notify_one();
}

/// Notes a miss of `len` at `now` in `missed`, and forgets those older than
/// [`AHEAD_RECENT_MS`].
fn note_miss(missed: &mut Vec<(u64, u32, u64)>, len: u64, now: u64) {
    missed.retain(|m| now.saturating_sub(m.2) < AHEAD_RECENT_MS);
    match missed.iter_mut().find(|m| m.0 == len) {
        Some(m) => {
            m.1 = m.1.saturating_add(1);
            m.2 = now;
        }
        None => missed.push((len, 1, now)),
    }
}

/// Of `missed` at `now`: the lengths to fill, missed most first (two at most).
fn lengths_to_fill(missed: &[(u64, u32, u64)], now: u64) -> Vec<u64> {
    let mut wanted: Vec<(u32, u64)> =
        missed.iter().filter(|m| m.1 >= AHEAD_MISSES && now.saturating_sub(m.2) < AHEAD_RECENT_MS).map(|m| (m.1, m.0)).collect();
    wanted.sort_unstable_by(|a, b| b.cmp(a));
    wanted.into_iter().take(2).map(|w| w.1).collect()
}

/// The thread that fills the pool ([`window_pool_ahead`]): at each miss, and
/// every 100 ms while lengths are wanted.
fn ahead_fill() {
    loop {
        {
            let mut woken = AHEAD_WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
            if !*woken {
                woken = AHEAD_WAKE.1.wait_timeout(woken, std::time::Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
            }
            *woken = false;
        }
        if !window_pool_ahead() {
            continue;
        }
        let now = crate::host::now_ms();
        let wanted = lengths_to_fill(&AHEAD_MISSED.lock().unwrap_or_else(|e| e.into_inner()), now);
        if wanted.is_empty() || crate::commit::pressed() || crate::residency::pressured() {
            continue;
        }
        let Some(made_by) = host() else { continue };
        'lengths: for len in wanted {
            loop {
                let there = WINDOW_POOL.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| p.len == len).count();
                if there >= AHEAD_FLOOR {
                    break;
                }
                if WINDOW_POOL_BYTES.fetch_add(len, Ordering::Relaxed) + len > window_pool_most() {
                    WINDOW_POOL_BYTES.fetch_sub(len, Ordering::Relaxed);
                    break 'lengths;
                }
                let Some((buffer, data)) = made_by.shared_buffer_as(len, crate::host::SharedFor::WindowAhead) else {
                    WINDOW_POOL_BYTES.fetch_sub(len, Ordering::Relaxed);
                    break 'lengths;
                };
                crate::host::name(&buffer, || format!("a window's buffer of {len:#x} bytes made ahead for the pool"));
                WINDOW_POOL_COUNTS[POOL_AHEAD].fetch_add(1, Ordering::Relaxed);
                WINDOW_POOL.lock().unwrap_or_else(|e| e.into_inner()).push(Pooled {
                    buffer,
                    data: data as usize,
                    len,
                    at: crate::host::now_ms(),
                });
            }
        }
    }
}

/// From the sweep (once a second): frees what lay in the pool unused for
/// [`WINDOW_POOL_IDLE_MS`] at `now` ([`crate::host::now_ms`]), and all of it
/// under memory pressure. Said when it frees any.
pub(crate) fn window_pool_idle(now: u64, pressed: bool) {
    if !window_pool_on() {
        return;
    }
    let gone: Vec<Pooled> = {
        let mut pool = WINDOW_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.is_empty() {
            return;
        }
        let (gone, kept) = std::mem::take(&mut *pool).into_iter().partition(|p| pressed || now.saturating_sub(p.at) >= WINDOW_POOL_IDLE_MS);
        *pool = kept;
        gone
    };
    if gone.is_empty() {
        return;
    }
    let bytes: u64 = gone.iter().map(|p| p.len).sum();
    WINDOW_POOL_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    WINDOW_POOL_COUNTS[POOL_FREED].fetch_add(gone.len() as u64, Ordering::Relaxed);
    tracing::info!(
        "windows' pool: {} buffers ({} MB) freed, {}; {} MB left in it (VICTORY_WINDOW_POOL_MB)",
        gone.len(),
        bytes >> 20,
        if pressed { "the PC's memory is short" } else { "none taken for 10 s" },
        WINDOW_POOL_BYTES.load(Ordering::Relaxed) >> 20
    );
    // (Freeing 4 MiB buffers: not on the submitting thread.)
    crate::host::later(move || drop(gone));
}

/// Windows' buffers taken from the pool since the start (the long-frame
/// line).
pub(crate) fn window_pool_taken() -> u64 {
    WINDOW_POOL_COUNTS[POOL_TAKEN].load(Ordering::Relaxed)
}

/// For the frame line's "copies by kind": the pool's counts since its last
/// call, per frame; nothing with the pool off.
fn window_pool_text(frames: f64) -> String {
    if !window_pool_on() {
        return "windows' pool off (VICTORY_WINDOW_POOL=0)".into();
    }
    static LAST: Mutex<[u64; 7]> = Mutex::new([0; 7]);
    let now: [u64; 7] = std::array::from_fn(|i| WINDOW_POOL_COUNTS[i].load(Ordering::Relaxed));
    let d: [f64; 7] = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::array::from_fn(|i| now[i].saturating_sub(last[i]) as f64 / frames);
        *last = now;
        d
    };
    format!(
        "windows' pool (VICTORY_WINDOW_POOL, at most {} MB): {:.2} buffers taken a frame instead of made, {:.2} given \
         ({:.2} ms zeroing them, off the asking threads), {:.2} turned away as it was full, {:.2} as something else still \
         held them, {:.2} freed unused, {:.2} made ahead (VICTORY_WINDOW_POOL_AHEAD={}); title buffers and views' own bytes \
         in it too: {} (VICTORY_WINDOW_POOL_KINDS); {} MB in it",
        window_pool_most() >> 20,
        d[POOL_TAKEN],
        d[POOL_GIVEN],
        d[POOL_ZERO_US] / 1e3,
        d[POOL_FULL],
        d[POOL_HELD],
        d[POOL_FREED],
        d[POOL_AHEAD],
        u8::from(window_pool_ahead()),
        if pool_kinds() { "yes" } else { "no" },
        WINDOW_POOL_BYTES.load(Ordering::Relaxed) >> 20
    )
}

/// The longest window made so far, for looking back far enough for windows
/// over an address.
static LONGEST_WINDOW: AtomicU64 = AtomicU64::new(WINDOW);

/// Since the start ([`window_reuse`]): asks that took a longer window and
/// the bytes their own would have had; shorter windows let go when a longer
/// one was made, and their bytes.
static WINDOW_REUSED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// For the memory line: [`WINDOW_REUSED`].
#[cfg(feature = "diagnostics")]
pub(crate) fn window_reused() -> [u64; 4] {
    [0, 1, 2, 3].map(|i| WINDOW_REUSED[i].load(Ordering::Relaxed))
}

/// Whether `key` is the window's own key in [`LOOSE`] (not an alias).
fn own_key(key: &(u64, u64), shadow: &Shadow) -> bool {
    *key == (shadow.start, shadow.len)
}

/// The keys `shadow` stands under in `map`: its own and its aliases, all at
/// its start ([`window_reuse`]).
fn keys_of(map: &BTreeMap<(u64, u64), Arc<Shadow>>, shadow: &Arc<Shadow>) -> Vec<(u64, u64)> {
    map.range((shadow.start, 0)..=(shadow.start, u64::MAX)).filter(|(_, s)| Arc::ptr_eq(s, shadow)).map(|(k, _)| *k).collect()
}

/// Whether nothing but `map` holds the window under its own key `key`: no
/// list, pass or thread holds the copy, and no descriptor slot its buffer.
fn held_by_map_alone(map: &BTreeMap<(u64, u64), Arc<Shadow>>, key: &(u64, u64), shadow: &Arc<Shadow>) -> bool {
    let keys = if window_reuse() { keys_of(map, shadow).len() } else { 1 };
    own_key(key, shadow) && Arc::strong_count(shadow) == keys && crate::host::references(&shadow.buffer) == 1
}

/// Of the windows from `start` (their own keys, `lens`), the longest that
/// holds `len` bytes, if longer: what an ask of `(start, len)` takes.
fn longer_from(lens: impl Iterator<Item = u64>, len: u64) -> Option<u64> {
    lens.filter(|&l| l > len).max()
}

/// The shorter windows from `start` that a new window of `len` bytes
/// supersedes: their own keys (`keys`, all from `start`) shorter than it.
fn superseded(keys: impl Iterator<Item = (u64, u64)>, start: u64, len: u64) -> Vec<(u64, u64)> {
    keys.filter(|&(s, l)| s == start && l < len).collect()
}

#[cfg(test)]
mod arena_staging_tests {
    use super::*;

    /// An arena of `pages` pages with no staging buffer, at memory of the
    /// test's own (never let go, as an arena). Its bytes, and the copy.
    fn arena(pages: usize) -> (&'static mut [u8], Arc<Shadow>) {
        let bytes: &'static mut [u8] = Box::leak(vec![0u8; pages * PAGE].into_boxed_slice());
        let at = bytes.as_mut_ptr();
        // SAFETY: an interface pointer nothing calls.
        let none = unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none, at, 0, at as u64, (pages * PAGE) as u64);
        shadow.changes_only.store(true, Ordering::Relaxed);
        shadow.card = Some(Card {
            staging: None,
            plain: None,
            own: Some(OwnSide(Mutex::new(OwnPages { taken: vec![false; pages], ..Default::default() }))),
            before: Mutex::default(),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            size: (pages * PAGE) as u64,
            offset: 0,
        });
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        (bytes, shadow)
    }

    fn refresh(shadow: &Shadow) -> Vec<(usize, usize)> {
        shadow.own_refresh(shadow.own_side().unwrap(), 0, shadow.len as usize, false);
        std::mem::take(&mut *shadow.card.as_ref().unwrap().dirty.lock().unwrap())
    }

    /// What a send of `[at, at + n)` reads, as bytes and as words.
    fn sent(shadow: &Shadow, at: usize, n: usize) -> (Vec<u8>, Vec<[u32; 2]>) {
        let mut bytes = vec![0xEEu8; n];
        let mut pairs = vec![[0u32; 2]; n / 4];
        // SAFETY: room for the run and its words.
        unsafe {
            shadow.arena_send(&[(at, 0, n)], bytes.as_mut_ptr() as usize, &[(at, at + n)], pairs.as_mut_ptr() as usize);
        }
        (bytes, pairs)
    }

    /// The first refresh sends every page whole; after it a send reads what
    /// the staging buffer would hold: the page's bytes of the last refresh
    /// while the arena changed since, and the dwords that changed go up at
    /// the next refresh, as with the staging buffer.
    #[test]
    fn an_arena_without_staging_sends_what_the_staging_buffer_held() {
        let (bytes, shadow) = arena(3);
        bytes[PAGE + 8] = 7;
        // Before any refresh a page reads as a fresh staging buffer: zeros.
        assert_eq!(sent(&shadow, PAGE, 16).0, vec![0; 16]);
        assert_eq!(refresh(&shadow), vec![(0, 3 * PAGE)]);
        assert!(shadow.nothing_new(shadow.start as usize, shadow.len as usize));
        assert_eq!(sent(&shadow, PAGE + 8, 4).0, vec![7, 0, 0, 0]);
        // `crate::memory` writes a dword: until the next refresh a send reads
        // the bytes from before it.
        {
            let _writing = shadow.arena_write(PAGE + 8, 4);
            bytes[PAGE + 9] = 9;
        }
        assert!(!shadow.nothing_new(shadow.start as usize, shadow.len as usize));
        let (old, pairs) = sent(&shadow, PAGE + 8, 4);
        assert_eq!(old, vec![7, 0, 0, 0]);
        assert_eq!(pairs, vec![[(PAGE + 8) as u32, 7]]);
        // The refresh finds that dword alone, and from then on sends it.
        assert_eq!(refresh(&shadow), vec![(PAGE + 8, PAGE + 12)]);
        assert_eq!(sent(&shadow, PAGE + 8, 4).0, vec![7, 9, 0, 0]);
        assert!(shadow.nothing_new(shadow.start as usize, shadow.len as usize));
        assert_eq!(refresh(&shadow), vec![]);
        // Written and written back: nothing goes up.
        {
            let _writing = shadow.arena_write(2 * PAGE, 4);
            bytes[2 * PAGE] = 1;
        }
        {
            let _writing = shadow.arena_write(2 * PAGE, 4);
            bytes[2 * PAGE] = 0;
        }
        assert_eq!(refresh(&shadow), vec![]);
        assert!(shadow.nothing_new(shadow.start as usize, shadow.len as usize));
    }
}

#[cfg(test)]
mod reuse_tests {
    use super::{WINDOW, longer_from, superseded};

    /// An ask of one cell takes the window of two cells from its start; of
    /// two windows that hold it, the longest; none that is not longer.
    #[test]
    fn an_ask_takes_the_longest_window_from_its_start() {
        assert_eq!(longer_from([2 * WINDOW].into_iter(), WINDOW), Some(2 * WINDOW));
        assert_eq!(longer_from([2 * WINDOW, 3 * WINDOW].into_iter(), WINDOW), Some(3 * WINDOW));
        assert_eq!(longer_from([WINDOW].into_iter(), WINDOW), None);
        assert_eq!(longer_from(std::iter::empty(), WINDOW), None);
    }

    /// A new window supersedes the shorter ones from its start only.
    #[test]
    fn a_longer_window_supersedes_the_shorter_ones_from_its_start() {
        let s = 0x1_0000_0000;
        let keys = [(s, WINDOW), (s, 2 * WINDOW), (s, 3 * WINDOW), (s + WINDOW, WINDOW)];
        assert_eq!(superseded(keys.into_iter(), s, 2 * WINDOW), vec![(s, WINDOW)]);
        assert_eq!(superseded(keys.into_iter(), s, 3 * WINDOW), vec![(s, WINDOW), (s, 2 * WINDOW)]);
        assert!(superseded(keys.into_iter(), s, WINDOW).is_empty());
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// The pool's buffers of `len` bytes, whatever other tests do (a length
    /// of this test's own).
    fn there(len: u64) -> usize {
        WINDOW_POOL.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| p.len == len).count()
    }

    /// A window's buffer let go comes back zeroed, for a window of its
    /// length only; one that something else still holds is not kept; what
    /// is not taken for a while is freed.
    #[test]
    fn a_let_go_window_buffer_comes_back_zeroed_for_its_length_only() {
        let Some(host) = crate::host::host() else { return };
        if !window_pool_on() {
            return;
        }
        const LEN: u64 = (1 << 16) * 3 + 4096;
        let (buffer, data) = host.shared_buffer_as(LEN, crate::host::SharedFor::Window).unwrap();
        // SAFETY: the mapping, `LEN` bytes.
        unsafe { data.write_bytes(0xa5, LEN as usize) };
        // Held twice: turned away.
        let other = buffer.clone();
        window_pool_give(PoolKind::Window, &buffer, data, LEN);
        drop(other);
        // Held by the window alone: kept, zeroed on the thread that lets go.
        window_pool_give(PoolKind::Window, &buffer, data, LEN);
        drop(buffer);
        let began = std::time::Instant::now();
        while there(LEN) == 0 && began.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(there(LEN), 1, "kept once");
        // (Asked as a view's: a window's miss would be noted for the
        // pool's filling ahead.)
        assert!(window_pool_take(PoolKind::View, LEN - 4096).is_none(), "another length");
        let (_buffer, again) = window_pool_take(PoolKind::Window, LEN).expect("taken back");
        assert_eq!(again, data, "the same buffer, mapped where it was");
        // SAFETY: as above.
        let bytes = unsafe { std::slice::from_raw_parts(again, LEN as usize) };
        assert!(bytes.iter().all(|&b| b == 0), "zeroed");
        assert_eq!(there(LEN), 0);

        // Not taken for 10 s: freed by the sweep.
        let (b, d) = host.shared_buffer_as(LEN, crate::host::SharedFor::Window).unwrap();
        window_pool_give(PoolKind::Window, &b, d, LEN);
        drop(b);
        let began = std::time::Instant::now();
        while there(LEN) == 0 && began.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        window_pool_idle(crate::host::now_ms(), false);
        assert_eq!(there(LEN), 1, "not idle yet");
        window_pool_idle(crate::host::now_ms() + WINDOW_POOL_IDLE_MS, false);
        assert_eq!(there(LEN), 0, "idle: freed");
    }

    /// The pool is filled ahead for a length missed twice lately, the two
    /// missed most at most; a miss long ago is forgotten.
    #[test]
    fn lengths_missed_lately_are_filled_ahead_the_most_missed_first() {
        const M: u64 = 1 << 20;
        let mut missed = Vec::new();
        note_miss(&mut missed, 4 * M, 1_000);
        assert!(lengths_to_fill(&missed, 1_000).is_empty(), "missed once");
        note_miss(&mut missed, 4 * M, 1_100);
        for at in [1_200, 1_300, 1_400] {
            note_miss(&mut missed, 2 * M, at);
        }
        note_miss(&mut missed, M, 1_450);
        note_miss(&mut missed, M, 1_460);
        assert_eq!(lengths_to_fill(&missed, 1_500), vec![2 * M, 4 * M], "the two missed most");
        // Long after: forgotten, and nothing filled.
        assert!(lengths_to_fill(&missed, 1_500 + AHEAD_RECENT_MS).is_empty());
        note_miss(&mut missed, 8 * M, 1_500 + AHEAD_RECENT_MS);
        assert_eq!(missed.len(), 1, "the old misses went at the next note");
    }

    /// A title buffer's or a view's buffer goes to the pool only with the
    /// kinds on and up to 4 MiB; a copy of no kind never does.
    #[test]
    fn only_kinds_of_the_pool_and_not_too_wide_are_given() {
        let Some(host) = crate::host::host() else { return };
        if !pool_kinds() {
            return;
        }
        const WIDE: u64 = POOL_KIND_MOST + (1 << 16);
        let (buffer, data) = host.shared_buffer_as(WIDE, crate::host::SharedFor::Buffer).unwrap();
        window_pool_give(PoolKind::Buffer, &buffer, data, WIDE);
        window_pool_give(PoolKind::None, &buffer, data, WIDE);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(there(WIDE), 0);
        const LEN: u64 = 3 * 256 + (1 << 16) * 5;
        let (buffer, data) = host.shared_buffer_as(LEN, crate::host::SharedFor::View).unwrap();
        window_pool_give(PoolKind::View, &buffer, data, LEN);
        drop(buffer);
        let began = std::time::Instant::now();
        while there(LEN) == 0 && began.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Given by a view, taken by a title buffer of the same width.
        assert!(window_pool_take(PoolKind::Buffer, LEN).is_some());
    }
}

/// Takes out of `map` the windows a new window `(start, len)` supersedes
/// ([`superseded`]) that nothing but the map holds, with their aliases.
/// Under [`LOOSE`]'s write lock; the caller retires what comes back.
fn let_go_superseded(map: &mut BTreeMap<(u64, u64), Arc<Shadow>>, start: u64, len: u64) -> Vec<Arc<Shadow>> {
    let own = map.range((start, 0)..=(start, u64::MAX)).filter(|(k, s)| own_key(k, s)).map(|(k, _)| *k);
    let mut gone = Vec::new();
    for key in superseded(own, start, len) {
        let keys = match map.get(&key) {
            Some(shadow) if held_by_map_alone(map, &key, shadow) => keys_of(map, shadow),
            _ => continue,
        };
        let mut removed = None;
        for k in keys {
            if let Some(s) = map.remove(&k) {
                removed.get_or_insert(s);
            }
        }
        gone.extend(removed);
    }
    if !gone.is_empty() {
        LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
        LOOSE_GONE.fetch_add(1, Ordering::SeqCst);
    }
    gone
}

/// What [`loose`] notes of a window it hands out for an ask of `[address,
/// end)`: when it was asked for (what [`let_go_idle`] goes by), the range
/// ever asked for, asks without a length.
fn noted(shadow: &Shadow, address: u64, end: u64, unsized_ask: bool) {
    // (Read first: the lines are shared by all recording threads.)
    let now = crate::host::moment();
    if shadow.used.load(Ordering::Relaxed) != now {
        shadow.used.store(now, Ordering::Relaxed);
    }
    if shadow.asked[0].load(Ordering::Relaxed) > address {
        shadow.asked[0].fetch_min(address, Ordering::Relaxed);
    }
    if shadow.asked[1].load(Ordering::Relaxed) < end {
        shadow.asked[1].fetch_max(end, Ordering::Relaxed);
    }
    // (Only whether there were any is read: counted once.)
    if unsized_ask && shadow.unsized_asks.load(Ordering::Relaxed) == 0 {
        shadow.unsized_asks.fetch_add(1, Ordering::Relaxed);
    }
    // The highest byte an ask with a length named (`crate::synctell`'s reach
    // of root views; with its counters only).
    if !unsized_ask && crate::synctell::counting() && shadow.reach.load(Ordering::Relaxed) < end {
        shadow.reach.fetch_max(end, Ordering::Relaxed);
    }
}

/// [`loose`] for a thread that holds what it finds ([`HELD`]): the window
/// is kept with the ask where its range names it alone (`at`: the counts the
/// ask was answered at, taken before).
fn loose_held(address: u64, end: u64, len: u64, any: bool, at: Option<(u64, u64)>) -> Option<Arc<Shadow>> {
    let unsized_ask = len <= 1;
    let gone = LOOSE_GONE.load(Ordering::SeqCst);
    let shadow = loose(address, end, unsized_ask, any)?;
    let named = !(unsized_ask && tails()) && !(any && fine() && !unsized_ask);
    if named {
        HELD.with(|h| h.borrow_mut().remember(address, len, at, gone, &shadow));
    }
    Some(shadow)
}

fn loose(address: u64, end: u64, unsized_ask: bool, any: bool) -> Option<Arc<Shadow>> {
    let (cell, _) = window_of(address, end, WINDOW);
    let named = window_of(address, end, if unsized_ask { WINDOW } else { window() });
    // Under the lock, with the handing out: see `let_go_idle`.
    let note = |shadow: &Shadow| noted(shadow, address, end, unsized_ask);
    let choose = |map: &BTreeMap<(u64, u64), Arc<Shadow>>| {
        if unsized_ask && tails() {
            let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
            longest_tail(there, address, end).unwrap_or_else(|| tail_of(address, end))
        } else if any && fine() && !unsized_ask {
            // The windows that begin in the ask's cell at or below the ask (one
            // that begins in a cell below and reaches this far is passed over:
            // the ask then makes its own).
            let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
            holder(there, address, end).unwrap_or(named)
        } else {
            named
        }
    };
    // The window is there already (nearly always): readers share the lock for
    // every mode (fixed grid, fine grid, and tails).
    let (start, len) = {
        let map = match LOOSE.try_read() {
            Ok(map) => map,
            Err(_) => {
                let _wait = crate::list::thin::timed(crate::list::thin::Cost::Windows);
                LOOSE.read().unwrap_or_else(|e| e.into_inner())
            }
        };
        let key = choose(&map);
        if let Some(shadow) = map.get(&key) {
            note(shadow);
            return Some(shadow.clone());
        }
        key
    };
    // A longer window from the same start holds the ask: taken, and found
    // under the ask's key from now on ([`window_reuse`]).
    let reuse = window_reuse() && (start, len) == named;
    if reuse {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        if let Some(shadow) = map.get(&(start, len)) {
            note(shadow);
            return Some(shadow.clone());
        }
        let own = map.range((start, 0)..=(start, u64::MAX)).filter(|(k, s)| own_key(k, s)).map(|(k, _)| k.1);
        if let Some(longer) = longer_from(own, len)
            && let Some(shadow) = map.get(&(start, longer)).cloned()
        {
            note(&shadow);
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
            map.insert((start, len), shadow.clone());
            WINDOW_REUSED[0].fetch_add(1, Ordering::Relaxed);
            WINDOW_REUSED[1].fetch_add(len, Ordering::Relaxed);
            return Some(shadow);
        }
    }
    // Build the host buffer OUTSIDE `LOOSE.write()` so D3D12 resource creation
    // and residency waits (1-3 ms) never block concurrent list translation
    // threads looking up existing windows. If another thread races to insert
    // the same window first, our unused `Shadow` drops cleanly outside the lock.
    let again = RULED_COUNTS[0].load(Ordering::Relaxed) > 0
        && RULED.lock().unwrap_or_else(|e| e.into_inner()).made((start, len), crate::host::now_ms());
    // (`VICTORY_WINDOWS_UNMAPPED_GO=1`: one that rule let go lately is
    // counted; an atomic read without.)
    crate::unmapped::made((start, len));
    let began = again.then(std::time::Instant::now);
    let made = {
        let placed = match crate::port::place_for(start, len, true) {
            Some(placed) => Some((placed, false)),
            None => crate::inplace::place_for(start, len, true).map(|placed| (placed, crate::inplace::tells())),
        };
        if let Some((placed, tells)) = placed {
            Arc::new(Shadow::placed(placed, start, len, true, tells))
        } else {
            let _made = crate::list::thin::timed(crate::list::thin::Cost::Buffer);
            // One buffer in the card's memory, filled by the CPU through the bus.
            if let Some((buffer, data)) = window_mapped_for(len) {
                crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} mapped on the card"));
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                let mut shadow = Shadow::new(buffer, data, gpu, start, len);
                shadow.window = true;
                shadow.mapped = true;
                Arc::new(shadow)
            } else {
                let made_by = host()?;
                // A let-go window's buffer of the same length, zeroed, if
                // the pool holds one ([`window_pool_on`]); else a new one.
                let shared = || {
                    let (buffer, data) = match window_pool_take(PoolKind::Window, len) {
                        Some(pooled) => pooled,
                        None => made_by.shared_buffer_as(len, crate::host::SharedFor::Window)?,
                    };
                    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x}"));
                    Some((buffer, data))
                };
                // With `card_side_plain`, the CPU's side of one that gets a
                // card side is plain memory; one that gets none is read by
                // shaders, a shared buffer as ever.
                let side_made = if cards() && card_side_plain() { None } else { Some(shared()?) };
                // With room for windows on the card (`window_card_most`): shaders get a
                // buffer there, and the one just made is the CPU's side.
                let (buffer, data, card) = match window_card_for(len).or_else(|| geometry_card_for(start, len)) {
                    Some(on_card) => {
                        crate::host::name(&on_card, || format!("title memory {start:#x}+{len:#x} on the card"));
                        let (staging, plain, data) = match side_made {
                            Some((buffer, data)) => (Some(buffer), None, data),
                            None => match PlainSide::new(len) {
                                Some(side) => {
                                    let data = side.at as *mut u8;
                                    (None, Some(side), data)
                                }
                                None => match shared() {
                                    Some((buffer, data)) => (Some(buffer), None, data),
                                    None => {
                                        // (`window_card_for` counted it.)
                                        WINDOW_CARD_BYTES.fetch_sub(len, Ordering::Relaxed);
                                        return None;
                                    }
                                },
                            },
                        };
                        let card = Card {
                            staging,
                            plain,
                            own: None,
                            before: Mutex::default(),
                            dirty: Mutex::default(),
                            sent: Mutex::default(),
                            touched: Default::default(),
                            size: len,
                            offset: 0,
                        };
                        (on_card, data, Some(card))
                    }
                    None => {
                        let (buffer, data) = match side_made {
                            Some(made) => made,
                            None => shared()?,
                        };
                        (buffer, data, None)
                    }
                };
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                tracing::debug!(
                    start = format_args!("{start:#x}"),
                    len,
                    "loose memory copied to the host"
                );
                let mut shadow = Shadow::new(buffer, data, gpu, start, len);
                shadow.window = true;
                shadow.card = card;
                shadow.pool = PoolKind::Window;
                Arc::new(shadow)
            }
        }
    };
    if let Some(began) = began {
        let us = began.elapsed().as_micros() as u64;
        RULED_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        RULED_COUNTS[2].fetch_add(us, Ordering::Relaxed);
        RULED_COUNTS[3].fetch_max(us, Ordering::Relaxed);
    }
    // Its first copy to go ahead ([`copy_ahead`]): marked before the table
    // holds it, so that no other thread can find it, refresh it and copy it
    // unmarked while the copy ahead runs (`Shadow::hand_ahead`, 1). A window
    // that loses the race below goes, marked and never handed out.
    let ahead = copy_ahead() && made.mark_ahead();
    let (winner, superseded) = {
        let mut map = match LOOSE.try_write() {
            Ok(map) => map,
            Err(_) => {
                let _wait = crate::list::thin::timed(crate::list::thin::Cost::Windows);
                LOOSE.write().unwrap_or_else(|e| e.into_inner())
            }
        };
        let key = choose(&map);
        if let Some(existing) = map.get(&key) {
            note(existing);
            return Some(existing.clone());
        }
        note(&made);
        LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
        LONGEST_WINDOW.fetch_max(len, Ordering::Relaxed);
        WINDOWS_MADE.fetch_add(1, Ordering::Relaxed);
        map.insert((start, len), made.clone());
        // The shorter windows from this start that nothing holds: every ask
        // of theirs takes this one from now on.
        let superseded = if reuse { let_go_superseded(&mut map, start, len) } else { Vec::new() };
        (made, superseded)
    };
    for shadow in superseded {
        WINDOW_REUSED[2].fetch_add(1, Ordering::Relaxed);
        WINDOW_REUSED[3].fetch_add(shadow.len, Ordering::Relaxed);
        crate::host::retire(shadow);
    }
    if winner.card.is_some() {
        CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&winner));
        crate::geomcard::made(&winner);
    }
    if ahead {
        // The range the refresh of this ask would take: what it names, or,
        // asked without a length (a root view), from the ask to the window's
        // end (`draw.rs`: `refresh(list, a, s.left(a))`).
        let window_end = start + len;
        let to = if unsized_ask { window_end } else { end.min(window_end) };
        winner.hand_ahead(address.max(start) as usize, to as usize);
    }
    Some(winner)
}

/// Copies of single buffer views' own bytes ([`exact`]), by (start,
/// bytes), each with the asking that last took it; and the askings so far.
#[allow(clippy::type_complexity)]
static EXACT: Mutex<(u64, BTreeMap<(u64, u64), (Arc<Shadow>, u64)>)> = Mutex::new((0, BTreeMap::new()));

/// Since the last frame line: askings for such copies, and copies made.
static EXACT_STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A copy of the title memory `[address, address + len)` that starts at
/// `address` itself: for a buffer view whose bytes do not start on an
/// element of the copy its buffer has (`descriptor/host.rs` `view_home`).
/// A host view counts its first element from its buffer's start; a console
/// view starts at any address, and the title places views at ring
/// positions inside its big GPU heap. Such a view was refused and its slot
/// read zeros ("buffer view not on an element of its host copy", in every
/// run; upstream VIctory 86a5ed6 found its meshlet culling constants and
/// colour-bake parameter blocks among them and gives each a copy of its
/// own bytes, as here).
///
/// The copy is brought up to date and written back like any other (a list
/// refreshes the copy its view's slot shows, `buffer_copy`). Kept by
/// (start, bytes) for as long as a list or a slot holds it; of the others,
/// those not asked for lately go once there are many (ring positions
/// change every frame).
pub(crate) fn exact(address: u64, len: u64) -> Option<Arc<Shadow>> {
    /// Copies kept before the idle ones are looked for, and the askings an
    /// idle one stays for.
    const MANY: usize = 256;
    const LATELY: u64 = 512;
    /// The largest, and no view the title made on purpose: off its dwords.
    const MOST: u64 = 64 << 20;
    if len == 0 || len > MOST || !address.is_multiple_of(4) {
        return None;
    }
    EXACT_STATS[0].fetch_add(1, Ordering::Relaxed);
    let mut guard = EXACT.lock().unwrap_or_else(|e| e.into_inner());
    let (tick, map) = &mut *guard;
    *tick += 1;
    let now = *tick;
    if let Some((shadow, used)) = map.get_mut(&(address, len)) {
        *used = now;
        shadow.used.store(crate::host::moment(), Ordering::Relaxed);
        return Some(shadow.clone());
    }
    if map.len() >= MANY {
        // Held by the map alone (no list), its buffer by the copy alone (no
        // slot shows it), and not asked for lately.
        map.retain(|_, (shadow, used)| {
            Arc::strong_count(shadow) > 1 || crate::host::references(&shadow.buffer) > 1 || *used + LATELY > now
        });
    }
    let size = len.next_multiple_of(256);
    // A let-go buffer of the same size, zeroed, if the pool holds one
    // ([`pool_kinds`]); else a new one.
    let (buffer, data) = match window_pool_take(PoolKind::View, size) {
        Some(pooled) => pooled,
        None => host()?.shared_buffer_as(size, crate::host::SharedFor::View)?,
    };
    crate::host::name(&buffer, || format!("title view {address:#x}+{len:#x}"));
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, address, len);
    shadow.pool = PoolKind::View;
    let shadow = Arc::new(shadow);
    map.insert((address, len), (shadow.clone(), now));
    EXACT_STATS[1].fetch_add(1, Ordering::Relaxed);
    OWN_MADE.fetch_add(1, Ordering::Relaxed);
    Some(shadow)
}

/// Copies of single views' bytes made since the start.
pub(crate) static OWN_MADE: AtomicU64 = AtomicU64::new(0);

/// With the frame line: the buffer views that got a copy of their own
/// bytes ([`exact`]), per frame over `frames`, and the copies kept now.
/// Nothing while there are none.
pub(crate) fn exact_line(frames: f64) {
    let [asked, made] = [0, 1].map(|i| EXACT_STATS[i].swap(0, Ordering::Relaxed));
    if asked == 0 {
        return;
    }
    let kept = EXACT.lock().unwrap_or_else(|e| e.into_inner()).1.len();
    tracing::info!(
        "buffer views off their copy's elements (they were refused and read zeros; VICTORY_VIEW_BYTES=0 refuses them again): \
         {:.1} asked for per frame, {:.1} copies of their own bytes made per frame, {kept} kept",
        asked as f64 / frames,
        made as f64 / frames
    );
}

#[cfg(test)]
mod window_tests {
    use super::{
        WINDOW, cover, default_card_limits_mb, grid, holder, longest_tail, resolve_card_limits,
        tail_of, trimmed, window_of, window_victims,
    };

    #[test]
    fn window_budget_evicts_oldest_only_until_it_fits() {
        const M: u64 = 1 << 20;
        // Oldest first: 10, 20 and 30 MiB. Keeping 50 MiB must free only the
        // oldest copy (60 MiB left before, 50 MiB after).
        let entries = [(1u64, 10 * M, 1usize), (2, 20 * M, 2), (3, 30 * M, 3)];
        assert_eq!(window_victims(&entries, 50 * M), vec![0]);
        // A tighter cap takes the newest as well.
        assert_eq!(window_victims(&entries, 20 * M), vec![0, 1, 2]);
    }

    #[test]
    fn window_budget_counts_one_copy_under_several_keys_once() {
        const M: u64 = 1 << 20;
        // The first two entries are one copy; 50 MiB is live, not 80.
        // Without dedupe both would be picked to reach a 40 MiB cap.
        let entries = [(1u64, 30 * M, 7usize), (2, 30 * M, 7), (3, 20 * M, 8)];
        assert_eq!(window_victims(&entries, 40 * M), vec![0]);
    }

    #[test]
    fn card_limits_scale_with_local_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;

        // Unknown (WARP / query failure) and <= 12 GiB keep the 12 GB baseline.
        assert_eq!(default_card_limits_mb(None), (16, 512));
        assert_eq!(default_card_limits_mb(Some(8 * GIB)), (16, 512));
        assert_eq!(default_card_limits_mb(Some(11 * GIB)), (16, 512));
        assert_eq!(default_card_limits_mb(Some(12 * GIB)), (16, 512));

        // 16 GB tier (> 12 GiB, < 20 GiB), including WDDM budgets around 13.5–15 GiB.
        assert_eq!(default_card_limits_mb(Some(13 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(14 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(15 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(16 * GIB)), (4, 2048));

        // 24–32+ GB tier (>= 20 GiB): 1 MiB min, 25% of budget capped at 8192 MiB.
        assert_eq!(default_card_limits_mb(Some(20 * GIB)), (1, 5120));
        assert_eq!(default_card_limits_mb(Some(24 * GIB)), (1, 6144));
        assert_eq!(default_card_limits_mb(Some(32 * GIB)), (1, 8192));
        assert_eq!(default_card_limits_mb(Some(48 * GIB)), (1, 8192));

        // Explicit env overrides always win, clamp min to >= 1 MiB, and saturate on overflow.
        assert_eq!(resolve_card_limits(Some(32 * GIB), Some(8), Some(4096)), (8 * MIB, 4096 * MIB));
        assert_eq!(resolve_card_limits(Some(12 * GIB), Some(0), Some(1024)), (MIB, 1024 * MIB));
        assert_eq!(resolve_card_limits(None, Some(u64::MAX), Some(u64::MAX)), (u64::MAX, u64::MAX));
        assert_eq!(resolve_card_limits(None, None, None), (16 * MIB, 512 * MIB));
    }

    /// An ask that may take any window takes the longest that holds all of
    /// it, and none that holds only a part.
    #[test]
    fn an_ask_takes_the_longest_window_that_holds_it() {
        let cell = 0xd_1200_0000u64;
        let (ask, end) = (cell + 0x9_0000, cell + 0xb_0000);
        assert_eq!(holder([].into_iter(), ask, end), None);
        let there = [
            (cell, 0x4_0000),            // ends below the ask
            (cell + 0x8_0000, 0x2_0000), // holds its first half only
            (cell + 0x8_0000, 0x4_0000), // holds it
            (cell + 0x4_0000, 0x10_0000), // holds it, longer
            (cell + 0xa_0000, 0x40_0000), // begins above it
        ];
        assert_eq!(holder(there.into_iter(), ask, end), Some((cell + 0x4_0000, 0x10_0000)));
        // Of two as long, the one that begins lower.
        let two = [(cell + 0x8_0000, 0x8_0000), (cell + 0x4_0000, 0x8_0000)];
        assert_eq!(holder(two.into_iter(), ask, end), Some((cell + 0x4_0000, 0x8_0000)));
    }

    /// What windows lie over counts each byte once.
    #[test]
    fn overlapping_windows_cover_their_memory_once() {
        assert_eq!(cover([].into_iter()), 0);
        let apart = [(0x10_0000u64, 0x4_0000u64), (0x20_0000, 0x4_0000)];
        assert_eq!(cover(apart.into_iter()), 0x8_0000);
        // One inside another, one overlapping its end, one touching.
        let over = [
            (0x10_0000u64, 0x10_0000u64),
            (0x14_0000, 0x4_0000),
            (0x1c_0000, 0x8_0000),
            (0x24_0000, 0x4_0000),
        ];
        assert_eq!(cover(over.into_iter()), 0x18_0000);
    }

    /// The estimate of what smaller windows would leave out: below a tail's
    /// step for a window asked for without a length, outside the 1 MiB steps
    /// around the asks for the others; nothing for a window never asked.
    #[test]
    fn the_trim_estimate_follows_the_asks() {
        let cell = 0xd_1200_0000u64;
        // Asked without a length from 2.3 MiB in: the tail begins at 2.25.
        assert_eq!(trimmed(cell, WINDOW, cell + 0x24_cccc, cell + 0x25_0000, true), [0x24_0000, 0]);
        // With a length from 1.5 to 2.1 MiB: 1 to 3 MiB kept, 2 MiB left out.
        assert_eq!(trimmed(cell, WINDOW, cell + 0x18_0000, cell + 0x21_9999, false), [0, 0x20_0000]);
        // Asked to the cell's end: the last 3 MiB kept.
        assert_eq!(trimmed(cell, WINDOW, cell + 0x10_0001, cell + WINDOW, false), [0, 0x10_0000]);
        // Never asked (lowest above highest), or asks outside the window.
        assert_eq!(trimmed(cell, WINDOW, u64::MAX, 0, false), [0, 0]);
        assert_eq!(trimmed(cell, WINDOW, cell - 1, cell + 5, true), [0, 0]);
    }

    #[test]
    fn windows_go_sooner_once_there_are_many() {
        use super::{WINDOWS_MANY, window_idle_ms};
        // By free memory (five minutes with plenty of it) while they are few.
        assert_eq!(window_idle_ms(300_000, WINDOWS_MANY, 60), 300_000);
        // Many: after a minute, or sooner if memory is short.
        assert_eq!(window_idle_ms(300_000, WINDOWS_MANY + 1, 60), 60_000);
        assert_eq!(window_idle_ms(2_000, 8_368 << 20, 60), 2_000);
        // Off.
        assert_eq!(window_idle_ms(300_000, 8_368 << 20, 0), 300_000);
        // A turn at a time; what comes back stops it for a minute.
        let mut ruled = super::Ruled::default();
        assert!(ruled.turn(1_000) && !ruled.turn(2_999) && ruled.turn(3_000));
        ruled.gone.extend((0..20).map(|i| ((i, 1), 3_000)));
        assert!(!ruled.made((99, 1), 4_000), "never let go");
        assert!((0..8).all(|i| ruled.made((i, 1), 4_000)));
        assert!(!ruled.made((0, 1), 4_000), "once");
        assert!(ruled.turn(5_000), "eight are borne");
        assert!(ruled.made((8, 1), 14_001) && ruled.turn(15_000), "those of ten seconds ago do not count");
        assert!((9..17).all(|i| ruled.made((i, 1), 14_002)));
        assert!(!ruled.turn(74_001) && ruled.turn(74_002));
    }

    /// A tail runs from the ask's page to the end of its 4 MiB cell, and an
    /// ask takes the longest tail there is that holds it.
    #[test]
    fn tails_run_to_the_cells_end_and_the_longest_is_taken() {
        let cell = 0xd_1200_0000u64;
        let ask = cell + 0x12_3456;
        assert_eq!(tail_of(ask, ask + 1), (cell + 0x10_0000, WINDOW - 0x10_0000));
        // The cell's first page: the whole cell, the window there always was.
        assert_eq!(tail_of(cell + 0xffff, cell + 0x1_0000), (cell, WINDOW));
        let end = cell + WINDOW;
        let tail = |from: u64| (cell + from, WINDOW - from);
        // Nothing there, or only tails that begin above the ask.
        assert_eq!(longest_tail([].into_iter(), ask, ask + 1), None);
        assert_eq!(longest_tail([tail(0x20_0000)].into_iter(), ask, ask + 1), None);
        // The longest of those that hold the ask; windows that do not reach
        // the cell's end (cut on a finer grid for asks with a length) and
        // windows of other cells are not tails.
        let there = [
            (cell - WINDOW, WINDOW),
            (cell, 0x4_0000),
            tail(0x8_0000),
            tail(0x10_0000),
            (cell + 0x10_0000, 0x4_0000),
            tail(0x20_0000),
        ];
        assert_eq!(longest_tail(there.into_iter(), ask, ask + 1), Some(tail(0x8_0000)));
        let (start, bytes) = tail(0x8_0000);
        assert!(start <= ask && start + bytes == end);
        // The whole cell's window is the longest tail of all.
        let with_whole = [(cell, WINDOW), tail(0x8_0000)];
        assert_eq!(longest_tail(with_whole.into_iter(), ask, ask + 1), Some((cell, WINDOW)));
    }

    /// The setting takes powers of two from 64 KiB to 4 MiB; anything else
    /// leaves the grid as it was.
    #[test]
    fn the_grid_is_a_power_of_two_or_the_default() {
        assert_eq!(grid(None), WINDOW);
        assert_eq!(grid(Some(4096)), WINDOW);
        assert_eq!(grid(Some(1024)), 1 << 20);
        assert_eq!(grid(Some(256)), 256 << 10);
        assert_eq!(grid(Some(64)), 64 << 10);
        for bad in [0, 32, 100, 1000, 8192] {
            assert_eq!(grid(Some(bad)), WINDOW, "{bad}");
        }
    }

    /// A window holds its ask and is cut on the grid; on the default grid
    /// it is the window there always was.
    #[test]
    fn windows_hold_their_ask_on_the_grid() {
        let (address, end) = (0xd_1234_5678u64, 0xd_1234_5678u64 + 0x9000);
        assert_eq!(window_of(address, end, WINDOW), (0xd_1200_0000, 4 << 20));
        assert_eq!(window_of(address, end, 1 << 20), (0xd_1230_0000, 1 << 20));
        assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 256 << 10));
        // An ask across a grid line takes both cells.
        let end = address + 0x4_0000;
        assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 512 << 10));
        for g in [64u64 << 10, 256 << 10, 1 << 20, WINDOW] {
            let (start, len) = window_of(address, end, g);
            assert!(start <= address && start + len >= end);
            assert!(start % g == 0 && len % g == 0);
        }
    }
}

/// For device-removed reports: the copy of title memory whose host range
/// starts closest below host GPU address `va`, and where `va` is in it.
pub(crate) fn near(va: u64) -> String {
    let mut all: Vec<(u64, u64, u64)> = buffers_read()
        .values()
        .filter_map(|e| e.shadow.as_deref().map(|s| (s.gpu, s.start, s.len)))
        .collect();
    all.extend(
        LOOSE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.gpu, s.start, s.len)),
    );
    let below = all.iter().filter(|c| c.0 <= va).max();
    let above = all.iter().filter(|c| c.0 > va).min();
    let mut text = match below {
        Some(&(gpu, start, len)) => format!(
            "; the nearest title memory copy below it: {start:#x}+{len:#x} at host {gpu:#x}, offset {:#x}",
            va - gpu
        ),
        None => "; no title memory copy below it".into(),
    };
    if let Some(&(gpu, start, len)) = above {
        text.push_str(&format!(
            "; the nearest above: {start:#x}+{len:#x} at host {gpu:#x} ({} copies in all)",
            all.len()
        ));
    }
    text
}

/// The counts a copy found for `[address, address + len)` is valid at
/// ([`stamp`]): while they stay the same, a lookup there finds the same copy.
/// `None`: too wide to tell.
pub(crate) fn copies_stamp(address: u64, len: u64) -> Option<(u64, u64, u64)> {
    let (global, scoped) = stamp(address, len)?;
    Some((global, scoped, LOOSE_GONE.load(Ordering::Acquire)))
}

/// Buffers a thread found lately ([`lookup`]), by the stretch of title memory
/// where every ask finds that buffer: (start, reach, the buffer's end, the
/// counts of the stretch then, the copy) (`VICTORY_RECENT_FIND`, on). The
/// title's per-draw views lie at new offsets of a few big buffers each draw:
/// [`FOUND`], by ask, missed them all, and each went through the map's lock
/// and a dozen of its nodes (a sixth of the translating threads' time with
/// tables kept at the title's slots).
type Recent = (u64, u64, u64, (u64, u64), std::sync::Weak<Shadow>);

thread_local! {
    static RECENT: std::cell::RefCell<([Option<Recent>; 8], usize)> = const { std::cell::RefCell::new(([const { None }; 8], 0)) };
}

fn recent_on() -> bool {
    crate::toggled!("VICTORY_RECENT_FIND")
}

/// The buffer a recent find says `[address, end)` is in, if nothing in its
/// stretch changed since.
fn recent(address: u64, end: u64) -> Option<Arc<Shadow>> {
    if !recent_on() {
        return None;
    }
    let (start, reach, entry_end, at, weak) = RECENT.with(|r| {
        let r = r.borrow();
        r.0.iter()
            .flatten()
            .find(|(start, reach, entry_end, _, _)| *start <= address && address < *reach && end <= *entry_end)
            .cloned()
    })?;
    let _ = entry_end;
    if stamp(start, reach - start) != Some(at) {
        return None;
    }
    let shadow = weak.upgrade()?;
    // As [`found`]: whoever takes a copy out counts first.
    std::sync::atomic::fence(Ordering::SeqCst);
    (stamp(start, reach - start) == Some(at)).then_some(shadow)
}

/// Remembers that `[start, reach)` finds `shadow` (a buffer ending at
/// `entry_end`), under the map's read lock.
fn remember_recent(start: u64, reach: u64, entry_end: u64, shadow: &Arc<Shadow>) {
    if !recent_on() || reach <= start {
        return;
    }
    let Some(at) = stamp(start, reach - start) else {
        return;
    };
    RECENT.with(|r| {
        let mut r = r.borrow_mut();
        // The same stretch again: renewed in place.
        if let Some(slot) = r.0.iter_mut().find(|e| e.as_ref().is_some_and(|e| e.0 == start)) {
            *slot = Some((start, reach, entry_end, at, Arc::downgrade(shadow)));
            return;
        }
        let next = r.1;
        r.0[next] = Some((start, reach, entry_end, at, Arc::downgrade(shadow)));
        r.1 = (next + 1) % 8;
    });
}

#[cfg(test)]
mod held_tests {
    use super::{Arc, HELD, LOOSE_GONE, Ordering, find, find_with, let_go_held, register, unregister};

    /// Lends of this thread so far ([`super::Held::counts`]).
    fn lent() -> u64 {
        HELD.with(|h| h.borrow().counts[0])
    }

    /// Up to three tries (another test's change of a range that shares a
    /// count with this one's moves it too): whether one was lent `copy`.
    fn lends(address: u64, len: u64, copy: &Arc<super::Shadow>) -> bool {
        (0..3).any(|_| {
            let before = lent();
            find_with(address, len, |s| Arc::ptr_eq(s, copy)) == Some(true) && lent() == before + 1
        })
    }

    /// A translating thread lends the copy it found, the one `find` gives,
    /// holding it, until what the ask finds may have changed: a buffer let go,
    /// a window taken out. Letting go of what it holds leaves the copy to the
    /// tables alone.
    #[test]
    fn a_translating_thread_lends_what_it_found_until_it_may_have_changed() {
        if crate::host::host().is_none() {
            return;
        }
        crate::list::thin::translate_here(true);
        // Memory of our own, never freed: a buffer's, and memory outside buffers.
        let base = Box::leak(vec![0u8; 1 << 16].into_boxed_slice()).as_ptr() as u64;
        register(0x7e1d_0001, base, 1 << 16);
        let copy = find(base + 256, 64).unwrap();
        assert!(lends(base + 256, 64, &copy));
        // Held: the table's reference, this one, and the thread's.
        assert!(Arc::strong_count(&copy) >= 3);
        let_go_held();
        assert_eq!(Arc::strong_count(&copy), 2);
        // The buffer let go: what the thread held is not lent any more.
        let _ = find(base + 256, 64);
        unregister(0x7e1d_0001, base);
        assert_ne!(find_with(base + 256, 64, |s| Arc::ptr_eq(s, &copy)), Some(true));
        drop(copy);
        // A window outside buffers, until one is taken out.
        let loose = Box::leak(vec![0u8; 1 << 16].into_boxed_slice()).as_ptr() as u64;
        let window = find(loose + 64, 32).unwrap();
        assert!(window.window);
        assert!(lends(loose + 64, 32, &window));
        LOOSE_GONE.fetch_add(1, Ordering::SeqCst);
        let before = lent();
        assert_eq!(find_with(loose + 64, 32, |s| Arc::ptr_eq(s, &window)), Some(true));
        assert_eq!(lent(), before, "looked up again, not lent");
        let_go_held();
        crate::list::thin::translate_here(false);
    }
}