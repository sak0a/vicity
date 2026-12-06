//! The bind census (`VICTORY_BIND_CENSUS=1`, off by default; round 25): why
//! table entries miss the memo of `crate::draw` and take the slow path, what
//! moves the memo's stamp, and what binding costs on the translating
//! threads. A measurement only: with it on, nothing is decided otherwise,
//! things are only counted and timed.
//!
//! With it off, each place that counts costs one relaxed load of a byte
//! ([`on`]), read once per `State::bind`, `State::tables` or list chunk where
//! it can be. With it on, counts go into cells of the thread first and into
//! the shared counts now and then ([`count`]), as `crate::draw`'s memo
//! counts do, not by every entry of twelve threads at once.
//!
//! Times are read from the processor's time stamp counter (no system call):
//! elapsed time on the thread, preemption included, not the thread's own
//! processor time. All but the translating threads' chunks are sampled, 1
//! call in 16 per thread and place, and scaled by calls over sampled calls.
//! The counter's rate is measured against the system clock from the moment
//! the census is first read to each line, so it needs no wait of its own.
//!
//! One line every 5 s per title frame, beside the translating threads' line
//! (`crate::list::thin::line`), beginning with
//! `bind census (VICTORY_BIND_CENSUS=1), per title frame:`.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Whether the census is on (`VICTORY_BIND_CENSUS`, read once).
#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        2 => true,
        1 => false,
        _ => read(),
    }
}

#[cold]
fn read() -> bool {
    let on = crate::switch::on("VICTORY_BIND_CENSUS");
    if on {
        // Where the counter and the clock stood, and the counts the line
        // reports by difference, before the first count.
        let _ = START.get_or_init(|| (std::time::Instant::now(), ticks()));
        let [buffers, loose, scoped] = crate::shadow::copies_counts();
        LAST[0].store(buffers, Relaxed);
        LAST[1].store(loose, Relaxed);
        LAST[2].store(scoped, Relaxed);
        LAST[3].store(crate::host::moment(), Relaxed);
    }
    STATE.store(if on { 2 } else { 1 }, Relaxed);
    on
}

/// The processor's time stamp counter.
#[inline]
pub(crate) fn ticks() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // (A plain instruction any x86-64 has.)
        #[allow(unused_unsafe)]
        // SAFETY: reads the time stamp counter, nothing else.
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        now
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        static BEGAN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        BEGAN.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }
}

/// When the census was first read: the clock and the counter, for the
/// counter's rate.
static START: std::sync::OnceLock<(std::time::Instant, u64)> = std::sync::OnceLock::new();

/// The counter's ticks a second, from [`START`] to now (3 GHz until 10 ms
/// have passed).
fn rate() -> f64 {
    let Some(&(began, first)) = START.get() else {
        return 3e9;
    };
    let seconds = began.elapsed().as_secs_f64();
    let moved = ticks().saturating_sub(first) as f64;
    if seconds < 0.01 || moved < 1e6 { 3e9 } else { moved / seconds }
}

// What is counted: one number each, in [`COUNTS`].

/// `table_entry`: the quick return taken (made from the record, the memo
/// entry's stamp the same).
pub(crate) const ENTRY_QUICK: usize = 0;
/// `table_entry`: a constant buffer of a table kept at the title's slots
/// (`kept && kind == Cbv`): never quick, made by the mirror each time.
pub(crate) const ENTRY_KEPT_CBV: usize = 1;
/// `table_entry`: slow because `VICTORY_ENTRY_QUICK` (or the memo) is off.
pub(crate) const ENTRY_QUICK_OFF: usize = 2;
/// `table_entry`: slow because the host slot is not made from the record
/// (`HostHeap::made_from` false), by why (`HostHeap::not_made_from`, 0 to 6
/// in [`NOT_MADE`]'s order): this index plus the why.
pub(crate) const ENTRY_NOT_MADE: usize = 3;
/// Why `made_from` was false.
const NOT_MADE: [&str; 7] = [
    "not a view's record",
    "quick mirror off",
    "slot past the host heap",
    "host slot not made",
    "host slot made from another record",
    "host slot made from this record but not marked quick",
    "record no longer live",
];
/// `table_entry`: slow because the list's memo has no entry for the key.
pub(crate) const ENTRY_NO_MEMO: usize = 10;
/// `table_entry`: slow because the memo entry's stamp differs.
pub(crate) const ENTRY_STAMP: usize = 11;
/// Of those, each field that differs (one miss may count in more than one),
/// and those where only that one differs.
pub(crate) const STAMP_EPOCH: usize = 12;
pub(crate) const STAMP_COPIES: usize = 13;
pub(crate) const STAMP_MOMENT: usize = 14;
pub(crate) const STAMP_ONLY_EPOCH: usize = 15;
pub(crate) const STAMP_ONLY_COPIES: usize = 16;
pub(crate) const STAMP_ONLY_MOMENT: usize = 17;
/// `table_entry`'s slow path: `host.mirror` gave no view.
pub(crate) const MIRROR_NONE: usize = 18;
/// `entry_readable`: its memo found the entry done after all (the second
/// chance), went through `readable`, and of those the record was
/// rewritten meanwhile (`after != words`, not kept).
pub(crate) const READABLE_MEMO: usize = 19;
pub(crate) const READABLE_DONE: usize = 20;
pub(crate) const READABLE_REWRITTEN: usize = 21;
/// `tables`' fresh tables: found made in the list and ready for this reader
/// (the `once` return), found made and gone through with `readable` again,
/// no room for a new one, and the slots of those made from a template and
/// afresh.
pub(crate) const FRESH_READY: usize = 22;
pub(crate) const FRESH_AGAIN: usize = 23;
pub(crate) const FRESH_NO_ROOM: usize = 24;
pub(crate) const FRESH_TEMPLATE_SLOTS: usize = 25;
pub(crate) const FRESH_AFRESH_SLOTS: usize = 26;
/// `bind`: calls (not the rebinding one inside), of them graphics and
/// compute; of all, those with the same pipeline, root tables, stores and
/// tested depth as the list's bind before for the same kind, of those with
/// the same memo stamp too; and those with more than 8 tables, not compared.
pub(crate) const BINDS: usize = 27;
pub(crate) const BINDS_GRAPHICS: usize = 28;
pub(crate) const BINDS_COMPUTE: usize = 29;
pub(crate) const BINDS_SAME: usize = 30;
pub(crate) const BINDS_SAME_STAMP: usize = 31;
pub(crate) const BINDS_WIDE: usize = 32;
/// What moved a list's epoch (`HostList::changed_because`): this index plus
/// the why (`why::*`, named in [`EPOCH_NAMES`]).
const EPOCH: usize = 33;

/// Why a list's epoch moved: where `HostList::changed_because` was called.
pub(crate) mod why {
    /// `HostList::changed_something`, from anywhere not named.
    pub(crate) const UNNAMED: usize = 0;
    /// The list's reset (`clear_ran`).
    pub(crate) const RESET: usize = 1;
    /// `transition`: a texture the list holds moved to another state.
    pub(crate) const TRANSITION_HELD: usize = 2;
    /// `transition_held`: a texture new to the list.
    pub(crate) const TRANSITION_NEW: usize = 3;
    /// `transition_held`: a texture the list had moved to another state.
    pub(crate) const TRANSITION_MOVED: usize = 4;
    /// `twin_use`: what the twin needs or holds changed, or it is copied.
    pub(crate) const TWIN_USE: usize = 5;
    /// `twin_use`: a colour twin's use with nothing of that changed.
    pub(crate) const TWIN_USE_COLOUR: usize = 6;
    /// `twins_written`.
    pub(crate) const TWINS_WRITTEN: usize = 7;
    /// `settle` (each call, changed or not), by its caller: `twin_use`,
    /// `pass_plane`, `twin_copy`, `twins_to_depth`, `textures_back`.
    pub(crate) const SETTLE_TWIN_USE: usize = 8;
    pub(crate) const SETTLE_PLANE: usize = 9;
    pub(crate) const SETTLE_TWIN_COPY: usize = 10;
    pub(crate) const SETTLE_TO_DEPTH: usize = 11;
    pub(crate) const SETTLE_BACK: usize = 12;
    /// `defer_copy`: a copy of title memory at submission, not joined to
    /// the one before.
    pub(crate) const DEFER_COPY: usize = 13;
    /// `defer`: work run at submission.
    pub(crate) const DEFER: usize = 14;
    /// A placed copy (`host/place.rs`).
    pub(crate) const PLACED: usize = 15;
}

const EPOCH_NAMES: [&str; 16] = [
    "unnamed",
    "list reset",
    "transition of a held texture",
    "transition, texture new to the list",
    "transition, texture moved",
    "twin use, changed",
    "twin use, colour twin unchanged",
    "twins written",
    "settle in twin use",
    "settle in plane pass",
    "settle in twin copy",
    "settle in twins to depth",
    "settle in texture back",
    "deferred copy",
    "deferred work",
    "placed copy",
];

// Round 26: what each of its switches did (`crate::draw`'s `cbv_kept`,
// `group_memo`, `epoch_scope`), from [`R26`] on. Their audits count with the
// census off too (an audit run is not timed), and their part of the line is
// written then alone ([`r26_line`]).
const R26: usize = EPOCH + EPOCH_NAMES.len();
/// `VICTORY_CBV_KEPT`: what `HostHeap::constant_kept` found or did for a
/// kept table's constant buffer in the groups loop (`ConstantKept`): made
/// from the record already, lock-free and under the lock; made now; left to
/// the mirror because the record was rewritten under the lock, or refused.
pub(crate) const CBV_QUICK: usize = R26;
pub(crate) const CBV_ALREADY: usize = R26 + 1;
pub(crate) const CBV_MADE: usize = R26 + 2;
pub(crate) const CBV_REWRITTEN: usize = R26 + 3;
pub(crate) const CBV_REFUSED: usize = R26 + 4;
/// Groups some of whose constant buffers it went through, made afresh all
/// the same (a later one failed a check, or the table reaches past the
/// host heap).
pub(crate) const CBV_GROUP_AFRESH: usize = R26 + 5;
/// `1`: kept constant buffers of the direct loop left at `tabled_in`.
pub(crate) const CBV_DONE: usize = R26 + 6;
/// `audit`: entries compared before and after the mirror; of them, the
/// mirror changed what the slot is made from, keeps or holds (must be 0);
/// the record rewritten since the groups loop (not compared); not gone
/// through in the groups loop.
pub(crate) const CBV_AUDIT_SAME: usize = R26 + 7;
pub(crate) const CBV_AUDIT_DIFFERS: usize = R26 + 8;
pub(crate) const CBV_AUDIT_REWRITTEN: usize = R26 + 9;
pub(crate) const CBV_AUDIT_UNSEEN: usize = R26 + 10;
/// `VICTORY_GROUP_MEMO`: groups asked; hits and their entries; misses by
/// why (no memo of the table, its stamp, the reader or shape, a record
/// word, a slot not made from its record, a record no longer live); hits
/// with views released since, all live; memos written; not written (an
/// entry ended neither quick nor gone through, or their stamps differ);
/// groups not asked because their entries lie among another's.
pub(crate) const GM_ASKED: usize = R26 + 11;
pub(crate) const GM_HITS: usize = R26 + 12;
pub(crate) const GM_HIT_ENTRIES: usize = R26 + 13;
pub(crate) const GM_MISS_NONE: usize = R26 + 14;
pub(crate) const GM_MISS_STAMP: usize = R26 + 15;
pub(crate) const GM_MISS_READER: usize = R26 + 16;
pub(crate) const GM_MISS_RECORD: usize = R26 + 17;
pub(crate) const GM_MISS_QUICK: usize = R26 + 18;
pub(crate) const GM_MISS_GONE: usize = R26 + 19;
pub(crate) const GM_FORGOTTEN_LIVE: usize = R26 + 20;
pub(crate) const GM_WRITTEN: usize = R26 + 21;
pub(crate) const GM_NOT_WRITTEN: usize = R26 + 22;
pub(crate) const GM_INTERLEAVED: usize = R26 + 23;
/// `audit`: entries of hits that the entry's own test did not find quick,
/// by why (not made from the record, the memo entry's stamp, the tested
/// depth's flag: each must be 0), and those whose memo entry was let go
/// for room (`EntriesReady::MOST`).
pub(crate) const GM_AUDIT_MADE: usize = R26 + 24;
pub(crate) const GM_AUDIT_STAMP: usize = R26 + 25;
pub(crate) const GM_AUDIT_DEPTH: usize = R26 + 26;
pub(crate) const GM_AUDIT_EVICTED: usize = R26 + 27;
/// Fresh tables found made but gone through again, by why: not to be left
/// as they are (indexed slots, unordered access, `VICTORY_READY_ONCE=0`),
/// the epoch moved, the reader not among those brought up to date.
pub(crate) const FRESH_AGAIN_NOT_ONCE: usize = R26 + 28;
pub(crate) const FRESH_AGAIN_EPOCH: usize = R26 + 29;
pub(crate) const FRESH_AGAIN_READER: usize = R26 + 30;
/// `VICTORY_EPOCH_SCOPE=audit`: entries the epoch without new textures
/// would have found done, and of them those whose `readable` moved the
/// epoch (must be 0); the same for fresh tables.
pub(crate) const EP_ENTRY_HITS: usize = R26 + 31;
pub(crate) const EP_ENTRY_MOVED: usize = R26 + 32;
pub(crate) const EP_TABLE_HITS: usize = R26 + 33;
pub(crate) const EP_TABLE_MOVED: usize = R26 + 34;
const R26_COUNT: usize = 35;

// Round 27: the lean make of stale slots (`crate::draw`'s `slot_once`,
// `slot_defer`), from [`R27`] on. Its audit counts with the census off too,
// as round 26's do.
const R27: usize = R26 + R26_COUNT;
/// `VICTORY_SLOT_ONCE`: what `HostHeap::slot_once` found or did for an entry
/// whose slot was not made from its record (`SlotOnce`): made already,
/// lock-free and under the lock; made now; left to the mirror because the
/// record was rewritten under the lock; refused by why (this plus
/// `SlotRefused`, in [`SO_REFUSED_NAMES`]' order); missed by why (this plus
/// `SlotMissed`, [`SO_MISSED_NAMES`]).
pub(crate) const SO_QUICK: usize = R27;
pub(crate) const SO_ALREADY: usize = R27 + 1;
pub(crate) const SO_MADE: usize = R27 + 2;
pub(crate) const SO_REWRITTEN: usize = R27 + 3;
pub(crate) const SO_REFUSED: usize = R27 + 4;
const SO_REFUSED_NAMES: [&str; 6] =
    ["not a view's record", "past the host heap", "a sampler heap", "record no longer live", "in the texture queue", "in the spans of placed textures"];
pub(crate) const SO_MISSED: usize = SO_REFUSED + SO_REFUSED_NAMES.len();
const SO_MISSED_NAMES: [&str; 5] = ["no cache", "not in the cache", "copies stamp moved", "cache round moved", "no lean entry"];
/// `VICTORY_SLOT_DEFER=1`: entries whose slot's lock was held, left for
/// later (the memo vouched for them); held and not vouched for (or not on a
/// translating thread), waited for.
pub(crate) const SO_DEFERRED: usize = SO_MISSED + SO_MISSED_NAMES.len();
pub(crate) const SO_BUSY_WAITED: usize = SO_DEFERRED + 1;
/// Deferred slots made the lean way at the end of a `tables` call, at the
/// end of the chunk, before the list's close; made by the mirror instead (no
/// cache hit any more); and the ticks the drains waited for slot locks.
pub(crate) const SO_DRAIN_TABLES: usize = SO_DEFERRED + 2;
pub(crate) const SO_DRAIN_CHUNK: usize = SO_DEFERRED + 3;
pub(crate) const SO_DRAIN_CLOSE: usize = SO_DEFERRED + 4;
pub(crate) const SO_DRAIN_OLD: usize = SO_DEFERRED + 5;
pub(crate) const SO_DRAIN_WAIT_TICKS: usize = SO_DEFERRED + 6;
/// `VICTORY_SLOT_ONCE=audit`: lean makes compared with the mirror's making
/// of the same slot; of them different (must be 0), and by what differs
/// (this plus 0 to 6: made, quick, kept, descriptor and twin bytes, table
/// words, in buffers, twin flag; each must be 0); not compared: the record
/// rewritten meanwhile, a copy in the view's memory changed meanwhile (or
/// the cache entry gone), another thread made the slot in between.
pub(crate) const SO_AUDIT_COMPARED: usize = SO_DEFERRED + 7;
pub(crate) const SO_AUDIT_DIFFERS: usize = SO_DEFERRED + 8;
pub(crate) const SO_AUDIT_FIELD: usize = SO_DEFERRED + 9;
const SO_AUDIT_FIELDS: [&str; 7] = ["made", "quick", "kept", "descriptor or twin bytes", "table words", "in buffers", "twin flag"];
pub(crate) const SO_AUDIT_REWRITTEN: usize = SO_AUDIT_FIELD + SO_AUDIT_FIELDS.len();
pub(crate) const SO_AUDIT_MOVED: usize = SO_AUDIT_REWRITTEN + 1;
pub(crate) const SO_AUDIT_RACED: usize = SO_AUDIT_REWRITTEN + 2;
/// `VICTORY_SLOT_ONCE=audit`: slots left for later that a drain made the
/// lean way, then found not made from their record (it unchanged): must be 0.
pub(crate) const SO_AUDIT_UNMADE: usize = SO_AUDIT_REWRITTEN + 3;
/// `VICTORY_CBV_KEPT=1` (round 26) with round 27's fix: kept constant
/// buffers the groups loop made whose slot was not made from the record at
/// their entry (rewritten by the title in between): mirrored again there.
pub(crate) const CBV_AGAIN: usize = SO_AUDIT_REWRITTEN + 4;
const R27_COUNT: usize = CBV_AGAIN + 1 - R27;

// Round 28: why fresh tables are made afresh and gone through again, their
// reuse by content (`crate::draw`'s `fresh_reuse`), and why the lean make
// misses views its thread's cache does not hold (`slot_once_wide`), from
// [`R28`] on. The audits count with the census off too.
const R28: usize = R27 + R27_COUNT;
/// `tables`' fresh tables made in dynamic slots (afresh, from a template, or
/// with no room), by why they could not keep the title's slots
/// (`crate::draw::fresh_why_of`): this plus 0 to 10, in [`FR_AFRESH_NAMES`]'
/// order.
pub(crate) const FR_AFRESH: usize = R28;
const FR_AFRESH_NAMES: [&str; crate::draw::FRESH_WHYS] = [
    "constant buffers picked by index",
    "not a view heap's",
    "a constant buffer's slot past the host's or without a twin",
    "a constant buffer's slot holds no constant view",
    "a constant buffer not in place",
    "a constant buffer not aligned (256 bytes, 16 with port 5)",
    "a constant buffer's slot shows an older copy",
    "constant buffers keepable but slots past the host heap",
    "constant buffers with neither VICTORY_CBV_DIRECT nor port 5",
    "no constant buffers, slots past the host heap",
    "not known",
];
/// Of them, why none was made from a template (this plus 0 to 5, the
/// list's own `TEMPLATE_WHY`, [`FR_TEMPLATE_NAMES`]).
pub(crate) const FR_TEMPLATE: usize = FR_AFRESH + FR_AFRESH_NAMES.len();
const FR_TEMPLATE_NAMES: [&str; 6] = [
    "no shape (VICTORY_TABLE_TEMPLATES=0, no constant buffers, lists not holding or keeping views, or more than 256 slots)",
    "none of the shape yet",
    "the template did not fit",
    "made, a slot not keepable in one",
    "made, records changed or a constant buffer's slot not one",
    "made, refused (shape seen once, area full, a view missing)",
];
/// Fresh tables found made but gone through again, by why
/// (`crate::draw::fresh_again_why`: this plus 0 to 7, [`FR_AGAIN_NAMES`]).
pub(crate) const FR_AGAIN: usize = FR_TEMPLATE + FR_TEMPLATE_NAMES.len();
const FR_AGAIN_NAMES: [&str; 8] = [
    "VICTORY_READY_ONCE=0",
    "slots picked by index",
    "unordered access",
    "first found since made afresh (its making notes no reader)",
    "the list's epoch moved",
    "no reader ready at this epoch",
    "other readers ready",
    "16 readers ready, no room",
];
/// `VICTORY_FRESH_REUSE`: tables to be made afresh whose content (heap,
/// slot count, records) one made in this part of the list at another
/// address has (with `1` reused, with `audit` made all the same), their
/// slots; such a one made in another part (not reused); tables made afresh
/// whose records changed while they were made (not lent out).
pub(crate) const FR_REUSE_HITS: usize = FR_AGAIN + FR_AGAIN_NAMES.len();
pub(crate) const FR_REUSE_SLOTS: usize = FR_REUSE_HITS + 1;
pub(crate) const FR_REUSE_OTHER_PART: usize = FR_REUSE_HITS + 2;
pub(crate) const FR_REUSE_REWRITTEN: usize = FR_REUSE_HITS + 3;
/// `audit`: tables compared, of them with any slot different (must be 0);
/// slots different by what (descriptor bytes, raw twin, view size: this plus
/// 0 to 2, each must be 0); constant buffers' slots not compared.
pub(crate) const FR_AUDIT_COMPARED: usize = FR_REUSE_HITS + 4;
pub(crate) const FR_AUDIT_DIFFERS: usize = FR_REUSE_HITS + 5;
pub(crate) const FR_AUDIT_SLOTS: usize = FR_REUSE_HITS + 6;
const FR_AUDIT_NAMES: [&str; 3] = ["descriptor bytes", "raw twin", "view size"];
pub(crate) const FR_AUDIT_CONSTANTS: usize = FR_AUDIT_SLOTS + FR_AUDIT_NAMES.len();
/// `HostHeap::slot_once` missed because this thread's cache does not hold
/// the view (its first look): by kind of view (this plus 0 to 7,
/// [`MISS_KIND_NAMES`]), and those of a kind the cache keeps by why
/// (this plus 0 to 3, [`MISS_WHERE_NAMES`]) (`descriptor::host::missed_why`).
pub(crate) const MISS_KIND: usize = FR_AUDIT_CONSTANTS + 1;
const MISS_KIND_NAMES: [&str; 8] = [
    "buffer views",
    "buffer views whose memory has no copy (not kept)",
    "texture views (not kept)",
    "constant buffer views (not kept)",
    "placed buffers",
    "placed textures (not kept)",
    "samplers or other (not kept)",
    "records no longer live",
];
pub(crate) const MISS_WHERE: usize = MISS_KIND + MISS_KIND_NAMES.len();
const MISS_WHERE_NAMES: [&str; 4] = [
    "let go when this thread's cache was begun anew (full or 240 frames)",
    "let go for memory (cache round)",
    "made in another thread's cache",
    "made in no thread's cache yet",
];
/// `VICTORY_SLOT_ONCE_WIDE`: such misses whose view was made into the cache,
/// those not (a view the cache does not keep), and of the first the lean
/// makes that followed.
pub(crate) const WIDE_FILLED: usize = MISS_WHERE + MISS_WHERE_NAMES.len();
pub(crate) const WIDE_NOT_FILLED: usize = WIDE_FILLED + 1;
pub(crate) const WIDE_MADE: usize = WIDE_FILLED + 2;
/// Entries whose slot was "host slot not made" (`not_made` 3), by who last
/// made it from no record (`HostHeap::unmade_by`: this plus 0 to 5, in
/// [`UNMADE_NAMES`]' order, the first nobody since the heap was made).
pub(crate) const UNMADE: usize = WIDE_MADE + 1;
pub(crate) const UNMADE_NAMES: [&str; 6] = [
    "nobody since the start (never made)",
    "the records side, a record no view any more",
    "a draw or the heap pass, a record no view",
    "the records side, a view left waiting for a draw",
    "the texture flows (new texture later, stand-in, unkept)",
    "made stale by another view of its memory",
];
const R28_COUNT: usize = UNMADE + UNMADE_NAMES.len() - R28;

/// The longest a deferred slot waited from its entry to its making, in
/// ticks, since the last line ([`deferred_waited`]).
static DEFERRED_LONGEST: AtomicU64 = AtomicU64::new(0);

/// `table_entry`: what `HostHeap::slot_once` did (counted by the caller).
pub(crate) fn slot_once(did: crate::descriptor::host::SlotOnce) {
    use crate::descriptor::host::SlotOnce as S;
    count(match did {
        S::Quick => SO_QUICK,
        S::Already => SO_ALREADY,
        S::Made => SO_MADE,
        S::Rewritten => SO_REWRITTEN,
        S::Refused(why) => SO_REFUSED + (why as usize).min(SO_REFUSED_NAMES.len() - 1),
        S::Missed(why) => SO_MISSED + (why as usize).min(SO_MISSED_NAMES.len() - 1),
        S::Busy => return,
    });
}

/// A deferred slot was made `ticks` after its entry.
pub(crate) fn deferred_waited(ticks: u64) {
    if ticks > DEFERRED_LONGEST.load(Relaxed) {
        DEFERRED_LONGEST.fetch_max(ticks, Relaxed);
    }
}

/// What is timed: calls, sampled calls and sampled ticks each, from
/// [`TIMES`] on.
pub(crate) const T_CHUNK: usize = 0;
pub(crate) const T_BIND: usize = 1;
pub(crate) const T_PREPARE: usize = 2;
pub(crate) const T_TABLES: usize = 3;
pub(crate) const T_GROUPS: usize = 4;
pub(crate) const T_DIRECT: usize = 5;
pub(crate) const T_FRESH: usize = 6;
pub(crate) const T_SLOW: usize = 7;
pub(crate) const T_MIRROR: usize = 8;
pub(crate) const T_INDIRECT: usize = 9;
/// Round 26: `table_entry` of a kept table's constant buffer, whole (the
/// mirror, or with `VICTORY_CBV_KEPT=1` the quick end); `constant_kept` in
/// the groups loop; the group memo's question at a group's head.
pub(crate) const T_KEPT_ENTRY: usize = 10;
pub(crate) const T_CBV_KEPT: usize = 11;
pub(crate) const T_GROUP_MEMO: usize = 12;
/// Round 27: `HostHeap::slot_once` in `table_entry`, every call (a held lock
/// waited for included); of them the makes, timed from the call's start.
/// Against "of it host.mirror alone": the lean make's own time, outside it.
pub(crate) const T_SLOT_ONCE: usize = 13;
pub(crate) const T_SLOT_MADE: usize = 14;
const TIMED: usize = 15;
const TIMED_NAMES: [&str; TIMED] = [
    "translating chunks (unsampled)",
    "State::bind",
    "State::prepare_with (holds bind)",
    "State::tables",
    "its groups loop (constants in place or direct)",
    "its direct entries loop",
    "its fresh tables loop",
    "table_entry's slow path from host.mirror on",
    "of it host.mirror alone",
    "list::execute_indirect",
    "table_entry of kept constant buffers (round 26)",
    "HostHeap::constant_kept in the groups loop (VICTORY_CBV_KEPT)",
    "the group memo's question at a group's head (VICTORY_GROUP_MEMO)",
    "HostHeap::slot_once in table_entry (VICTORY_SLOT_ONCE)",
    "of it the lean makes",
];
const TIMES: usize = R28 + R28_COUNT;
const COUNT: usize = TIMES + 3 * TIMED;

/// Sampled: 1 call in this many per thread and place.
const EVERY: u32 = 16;

static COUNTS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

/// The census's counts the line reports by difference: `BUFFERS_CHANGED`,
/// `LOOSE_CHANGED`, `SCOPED_CHANGES` (`crate::shadow::copies_counts`) and
/// the moment, at the last line.
static LAST: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

struct Here {
    counts: [Cell<u64>; COUNT],
    /// Counted since the last flush.
    pending: Cell<u32>,
    /// Calls per timed place, for the sampling.
    every: [Cell<u32>; TIMED],
}

thread_local! {
    static HERE: Here = const {
        Here {
            counts: [const { Cell::new(0) }; COUNT],
            pending: Cell::new(0),
            every: [const { Cell::new(0) }; TIMED],
        }
    };
}

/// Counted in a thread's cells at most before they go into [`COUNTS`].
const FLUSH: u32 = 1024;

fn flush_here(h: &Here) {
    for (total, n) in COUNTS.iter().zip(&h.counts) {
        let n = n.take();
        if n > 0 {
            total.fetch_add(n, Relaxed);
        }
    }
    h.pending.set(0);
}

#[inline]
fn add_here(h: &Here, i: usize, n: u64) {
    let c = &h.counts[i];
    c.set(c.get() + n);
    let p = h.pending.get() + 1;
    if p >= FLUSH {
        flush_here(h);
    } else {
        h.pending.set(p);
    }
}

/// Counts one of `i` (the census is on: the caller asked [`on`]).
#[inline]
pub(crate) fn count(i: usize) {
    HERE.with(|h| add_here(h, i, 1));
}

/// Counts `n` of `i`.
#[inline]
pub(crate) fn add(i: usize, n: u64) {
    HERE.with(|h| add_here(h, i, n));
}

/// `HostList::changed_because`: the epoch moved for `why`.
#[inline]
pub(crate) fn epoch_moved(why: usize) {
    count(EPOCH + why.min(EPOCH_NAMES.len() - 1));
}

/// `table_entry`: not made from the record, for why `not` (0 to 6).
#[inline]
pub(crate) fn not_made(not: usize) {
    count(ENTRY_NOT_MADE + not.min(NOT_MADE.len() - 1));
}

/// This thread's counts go into the shared ones now (the end of a chunk).
pub(crate) fn flush() {
    HERE.with(flush_here);
}

/// A sampled call of a timed place, from [`start`] until dropped.
pub(crate) struct Timed {
    place: usize,
    began: u64,
    /// The end of the last part ([`lap`]).
    last: u64,
}

impl Drop for Timed {
    fn drop(&mut self) {
        let took = ticks().saturating_sub(self.began);
        HERE.with(|h| {
            add_here(h, TIMES + 3 * self.place + 1, 1);
            add_here(h, TIMES + 3 * self.place + 2, took);
        });
    }
}

/// A call of timed `place` (the census is on): counted, and timed if it is
/// this thread's 1 in [`EVERY`] there.
#[inline]
pub(crate) fn start(place: usize) -> Option<Timed> {
    HERE.with(|h| {
        add_here(h, TIMES + 3 * place, 1);
        let k = h.every[place].get();
        h.every[place].set(k.wrapping_add(1));
        (k % EVERY == 0).then(|| {
            let now = ticks();
            Timed { place, began: now, last: now }
        })
    })
}

/// [`start`] if the census is on.
#[inline]
pub(crate) fn timed(place: usize) -> Option<Timed> {
    if on() { start(place) } else { None }
}

/// A part of a call `timed` times ended here: counted as a call of `part`,
/// and timed from the end of the part before if the call is sampled.
#[inline]
pub(crate) fn lap(timed: &mut Option<Timed>, part: usize) {
    let now = timed.as_ref().map(|_| ticks());
    HERE.with(|h| {
        add_here(h, TIMES + 3 * part, 1);
        if let (Some(t), Some(now)) = (timed.as_mut(), now) {
            add_here(h, TIMES + 3 * part + 1, 1);
            add_here(h, TIMES + 3 * part + 2, now.saturating_sub(t.last));
            t.last = now;
        }
    });
}

/// A translating thread translated a chunk from `began` ([`ticks`]) to now:
/// timed every time, and the thread's counts go into the shared ones.
pub(crate) fn chunk_done(began: u64) {
    let took = ticks().saturating_sub(began);
    HERE.with(|h| {
        add_here(h, TIMES + 3 * T_CHUNK, 1);
        add_here(h, TIMES + 3 * T_CHUNK + 1, 1);
        add_here(h, TIMES + 3 * T_CHUNK + 2, took);
        flush_here(h);
    });
}

/// The census's line, per title frame (`frames` of them since the last
/// line); `tables` are `crate::draw`'s counts of tables made afresh, found
/// made and made from a template over the same time (its memo line takes
/// them).
pub(crate) fn line(frames: f64, tables: [u64; 3]) -> String {
    flush();
    let n: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Relaxed)).collect();
    let f = |x: u64| x as f64 / frames;
    let rate = rate();
    let not_made: u64 = n[ENTRY_NOT_MADE..ENTRY_NOT_MADE + NOT_MADE.len()].iter().sum();
    let slow = n[ENTRY_KEPT_CBV] + n[ENTRY_QUICK_OFF] + not_made + n[ENTRY_NO_MEMO] + n[ENTRY_STAMP];
    // (Kept constant buffers left at `tabled_in`, `VICTORY_CBV_KEPT=1`, and
    // entries whose slot was left for later, `VICTORY_SLOT_DEFER=1`: asked,
    // neither quick nor slow.)
    let asked = n[ENTRY_QUICK] + n[CBV_DONE] + n[SO_DEFERRED] + slow;
    let not_made_parts: Vec<String> =
        NOT_MADE.iter().enumerate().map(|(k, name)| format!("{name} {:.0}", f(n[ENTRY_NOT_MADE + k]))).collect();
    let mut epochs: Vec<(u64, &str)> =
        EPOCH_NAMES.iter().enumerate().map(|(k, name)| (n[EPOCH + k], *name)).filter(|&(c, _)| c > 0).collect();
    epochs.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let epoch_total: u64 = epochs.iter().map(|e| e.0).sum();
    let epoch_parts: Vec<String> = epochs.iter().take(12).map(|(c, name)| format!("{name} {:.0}", f(*c))).collect();
    let [buffers, loose, scoped] = crate::shadow::copies_counts();
    let moment = crate::host::moment();
    let was = [LAST[0].swap(buffers, Relaxed), LAST[1].swap(loose, Relaxed), LAST[2].swap(scoped, Relaxed), LAST[3].swap(moment, Relaxed)];
    let copies = [buffers.wrapping_sub(was[0]), loose.wrapping_sub(was[1]), scoped.wrapping_sub(was[2])];
    let moment_frames = (moment >> 32).saturating_sub(was[3] >> 32);
    let moment_tenths = (moment & 0xffff_ffff).saturating_sub(was[3] & 0xffff_ffff);
    let times: Vec<String> = TIMED_NAMES
        .iter()
        .enumerate()
        .map(|(k, name)| {
            let (calls, sampled, ticks) = (n[TIMES + 3 * k], n[TIMES + 3 * k + 1], n[TIMES + 3 * k + 2]);
            // (Scaled by calls over sampled calls: about 16.)
            let all = if sampled == 0 { 0.0 } else { ticks as f64 * calls as f64 / sampled as f64 };
            let ns = if calls == 0 { 0.0 } else { all / rate * 1e9 / calls as f64 };
            format!("{name} {:.2} ms in {:.0} calls, {ns:.0} ns each", all / rate * 1e3 / frames, f(calls))
        })
        .collect();
    format!(
        "bind census (VICTORY_BIND_CENSUS=1), per title frame: \
         binds {:.0} ({:.0} graphics, {:.0} compute), with the same pipeline, root tables, stores and tested depth as the list's bind before {:.0} (of them with the same memo stamp too {:.0}; with more than 8 tables, not compared, {:.0}); \
         table entries asked {:.0}: quick {:.0}, slow {:.0} = kept constant buffers {:.0} + entry quick off {:.0} + host slot not made from the record {:.0} ({}) + no memo entry {:.0} + memo stamp moved {:.0} (epoch differs {:.0}, copies differ {:.0}, moment differs {:.0}; only the epoch {:.0}, only the copies {:.0}, only the moment {:.0}); slow paths whose mirror gave no view {:.0}; \
         entry_readable: found done by its memo after all {:.0}, gone through {:.0}, of them the record rewritten meanwhile (not kept) {:.0}; \
         the list epoch moved {:.0} ({}); \
         copies_changed moved {:.0} (BUFFERS_CHANGED {:.0}, LOOSE_CHANGED {:.0}, SCOPED_CHANGES {:.0}); the moment moved {:.2} (frames begun {:.2}, tenths of a second {:.2}); \
         fresh tables: found made and ready {:.0}, found made and gone through again {:.0}, from a template {:.0} ({:.0} slots), made afresh {:.0} ({:.0} slots), no room {:.1}; \
         {}; \
         {}; \
         {}; \
         time (time stamp counter at {:.3} GHz: elapsed on the thread, preemption included; sampled 1 in {EVERY} per thread and scaled): {}",
        f(n[BINDS]),
        f(n[BINDS_GRAPHICS]),
        f(n[BINDS_COMPUTE]),
        f(n[BINDS_SAME]),
        f(n[BINDS_SAME_STAMP]),
        f(n[BINDS_WIDE]),
        f(asked),
        f(n[ENTRY_QUICK]),
        f(slow),
        f(n[ENTRY_KEPT_CBV]),
        f(n[ENTRY_QUICK_OFF]),
        f(not_made),
        not_made_parts.join(", "),
        f(n[ENTRY_NO_MEMO]),
        f(n[ENTRY_STAMP]),
        f(n[STAMP_EPOCH]),
        f(n[STAMP_COPIES]),
        f(n[STAMP_MOMENT]),
        f(n[STAMP_ONLY_EPOCH]),
        f(n[STAMP_ONLY_COPIES]),
        f(n[STAMP_ONLY_MOMENT]),
        f(n[MIRROR_NONE]),
        f(n[READABLE_MEMO]),
        f(n[READABLE_DONE]),
        f(n[READABLE_REWRITTEN]),
        f(epoch_total),
        if epoch_parts.is_empty() { "nothing".to_string() } else { epoch_parts.join(", ") },
        f(copies.iter().sum()),
        f(copies[0]),
        f(copies[1]),
        f(copies[2]),
        f(moment_frames + moment_tenths),
        f(moment_frames),
        f(moment_tenths),
        f(n[FRESH_READY]),
        f(n[FRESH_AGAIN]),
        f(tables[2]),
        f(n[FRESH_TEMPLATE_SLOTS]),
        f(tables[0]),
        f(n[FRESH_AFRESH_SLOTS]),
        f(n[FRESH_NO_ROOM]),
        r26_part(&n, frames),
        r27_part(&n, frames, rate),
        r28_part(&n, frames),
        rate / 1e9,
        times.join("; ")
    )
}

/// Round 27's part of the line, from the counts `n` taken for it; `rate`:
/// the counter's ticks a second.
fn r27_part(n: &[u64], frames: f64, rate: f64) -> String {
    let f = |x: u64| x as f64 / frames;
    let [wc, slot, defer, room] = crate::draw::round27_modes();
    let refused: u64 = n[SO_REFUSED..SO_REFUSED + SO_REFUSED_NAMES.len()].iter().sum();
    let missed: u64 = n[SO_MISSED..SO_MISSED + SO_MISSED_NAMES.len()].iter().sum();
    let asked = n[SO_QUICK] + n[SO_ALREADY] + n[SO_MADE] + n[SO_REWRITTEN] + refused + missed + n[SO_DEFERRED];
    let parts = |at: usize, names: &[&str]| names.iter().enumerate().map(|(k, name)| format!("{name} {:.0}", f(n[at + k]))).collect::<Vec<_>>().join(", ");
    let fields = SO_AUDIT_FIELDS.iter().enumerate().map(|(k, name)| format!("{name} {:.0}", f(n[SO_AUDIT_FIELD + k]))).collect::<Vec<_>>().join(", ");
    let ms = |ticks: u64| ticks as f64 / rate * 1e3;
    let longest = DEFERRED_LONGEST.swap(0, Relaxed);
    let rooms = crate::draw::FRESH_ROOMS.each_ref().map(|c| c.swap(0, Relaxed));
    let tables = crate::descriptor::host::WC_TABLES.each_ref().map(|c| c.load(Relaxed));
    format!(
        "round 27: VICTORY_WC_ORDER={wc}: view heaps with their per-slot tables in write-back memory {} (refused, left in upload memory, {}, since the start); \
         VICTORY_SLOT_ONCE={slot}: entries not made from their record asked {:.0}: made already {:.0} (lock-free {:.0}, under the lock {:.0}), lean makes {:.0}, left to the mirror: record rewritten under the lock {:.0}, refused {:.0} ({}), missed {:.0} ({}); \
         VICTORY_SLOT_DEFER={defer}: left for later {:.0}, lock held and waited for {:.0}; made at the end of tables {:.0}, at the chunk's end {:.0}, before the close {:.0}, by the mirror {:.0}; the drains waited {:.3} ms for slot locks, the longest a slot waited {:.3} ms; \
         audit: lean makes compared {:.0}, different {:.0} (must be 0; by what: {}, each must be 0), not compared: record rewritten {:.0}, copies moved or entry gone {:.0}, slot made by another thread {:.0}; deferred slots left not made from their record after the drain {:.0} (must be 0); \
         kept constant buffers whose record was rewritten after the groups loop, mirrored again at the entry {:.0}; \
         VICTORY_FRESH_ROOM={room}: since the last line, maps begun with kept room {}, kept {}, let go as too many or too big {}",
        tables[0],
        tables[1],
        f(asked),
        f(n[SO_QUICK] + n[SO_ALREADY]),
        f(n[SO_QUICK]),
        f(n[SO_ALREADY]),
        f(n[SO_MADE]),
        f(n[SO_REWRITTEN]),
        f(refused),
        parts(SO_REFUSED, &SO_REFUSED_NAMES),
        f(missed),
        parts(SO_MISSED, &SO_MISSED_NAMES),
        f(n[SO_DEFERRED]),
        f(n[SO_BUSY_WAITED]),
        f(n[SO_DRAIN_TABLES]),
        f(n[SO_DRAIN_CHUNK]),
        f(n[SO_DRAIN_CLOSE]),
        f(n[SO_DRAIN_OLD]),
        ms(n[SO_DRAIN_WAIT_TICKS]) / frames,
        ms(longest),
        f(n[SO_AUDIT_COMPARED]),
        f(n[SO_AUDIT_DIFFERS]),
        fields,
        f(n[SO_AUDIT_REWRITTEN]),
        f(n[SO_AUDIT_MOVED]),
        f(n[SO_AUDIT_RACED]),
        f(n[SO_AUDIT_UNMADE]),
        f(n[CBV_AGAIN]),
        rooms[0],
        rooms[1],
        rooms[2],
    )
}

/// Round 26's part of the line, from the counts `n` taken for it.
fn r26_part(n: &[u64], frames: f64) -> String {
    let f = |x: u64| x as f64 / frames;
    let [cbv, memo, scope] = crate::draw::round26_modes();
    let resolved = n[CBV_QUICK] + n[CBV_ALREADY] + n[CBV_MADE];
    format!(
        "round 26: VICTORY_CBV_KEPT={cbv}: kept constant buffers gone through in the groups loop {:.0} (made from the record already {:.0}: lock-free {:.0}, under the lock {:.0}; made there {:.0}), left to the mirror: record rewritten under the lock {:.0}, refused {:.0}; groups gone through then made afresh {:.0}; entries left at tabled_in {:.0}; \
         audit: entries compared {:.0}, the mirror changed what the slot is made from, keeps or holds {:.0} (must be 0), record rewritten since the groups loop {:.0}, not gone through there {:.0}; \
         VICTORY_GROUP_MEMO={memo}: groups asked {:.0} (not asked, entries among another group's {:.0}), hits {:.0} ({:.0} entries), misses: no memo of the table {:.0}, stamp {:.0}, reader or shape {:.0}, a record word {:.0}, a slot not made from its record {:.0}, a record no longer live {:.0} (views released since, all live {:.0}); memos written {:.0}, not written {:.0}; \
         audit: entries of hits not found quick by their own test: not made from the record {:.0}, memo entry's stamp {:.0}, tested depth's flag {:.0} (each must be 0); memo entry let go for room {:.0}; \
         VICTORY_EPOCH_SCOPE={scope}: fresh tables gone through again because not to be left {:.0}, the epoch moved {:.0}, the reader not ready {:.0}; \
         audit: entries the epoch without new textures would have kept {:.0}, of them readable moved the epoch {:.0} (must be 0); fresh tables {:.0}, of them {:.0} (must be 0)",
        f(resolved),
        f(n[CBV_QUICK] + n[CBV_ALREADY]),
        f(n[CBV_QUICK]),
        f(n[CBV_ALREADY]),
        f(n[CBV_MADE]),
        f(n[CBV_REWRITTEN]),
        f(n[CBV_REFUSED]),
        f(n[CBV_GROUP_AFRESH]),
        f(n[CBV_DONE]),
        f(n[CBV_AUDIT_SAME] + n[CBV_AUDIT_DIFFERS]),
        f(n[CBV_AUDIT_DIFFERS]),
        f(n[CBV_AUDIT_REWRITTEN]),
        f(n[CBV_AUDIT_UNSEEN]),
        f(n[GM_ASKED]),
        f(n[GM_INTERLEAVED]),
        f(n[GM_HITS]),
        f(n[GM_HIT_ENTRIES]),
        f(n[GM_MISS_NONE]),
        f(n[GM_MISS_STAMP]),
        f(n[GM_MISS_READER]),
        f(n[GM_MISS_RECORD]),
        f(n[GM_MISS_QUICK]),
        f(n[GM_MISS_GONE]),
        f(n[GM_FORGOTTEN_LIVE]),
        f(n[GM_WRITTEN]),
        f(n[GM_NOT_WRITTEN]),
        f(n[GM_AUDIT_MADE]),
        f(n[GM_AUDIT_STAMP]),
        f(n[GM_AUDIT_DEPTH]),
        f(n[GM_AUDIT_EVICTED]),
        f(n[FRESH_AGAIN_NOT_ONCE]),
        f(n[FRESH_AGAIN_EPOCH]),
        f(n[FRESH_AGAIN_READER]),
        f(n[EP_ENTRY_HITS]),
        f(n[EP_ENTRY_MOVED]),
        f(n[EP_TABLE_HITS]),
        f(n[EP_TABLE_MOVED]),
    )
}

/// With the census off and a round 26 or 27 switch at `audit`: their parts
/// of the line alone (the audits count with the census off), per title
/// frame. Takes the counts, as [`line`] does.
pub(crate) fn r26_line(frames: f64) -> String {
    flush();
    let n: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Relaxed)).collect();
    format!(
        "bind census (round 26, 27 and 28 audits only; VICTORY_BIND_CENSUS=1 for the rest), per title frame: {}; {}; {}",
        r26_part(&n, frames),
        r27_part(&n, frames, rate()),
        r28_part(&n, frames)
    )
}

/// Round 28's part of the line, from the counts `n` taken for it.
fn r28_part(n: &[u64], frames: f64) -> String {
    let f = |x: u64| x as f64 / frames;
    let [reuse, wide] = crate::draw::round28_modes();
    let parts = |at: usize, names: &[&str]| {
        names.iter().enumerate().map(|(k, name)| format!("{name} {:.0}", f(n[at + k]))).collect::<Vec<_>>().join(", ")
    };
    let sum = |at: usize, len: usize| n[at..at + len].iter().sum::<u64>();
    format!(
        "round 28: fresh tables made in dynamic slots {:.0}, because {}; none from a template because {}; \
         found made and gone through again {:.0}, because {}; \
         VICTORY_FRESH_REUSE={reuse}: tables of a content made in this part of the list at another address {:.0} ({:.0} slots; reused with 1, made all the same with audit), in another part {:.0} (not reused), made afresh with records changed meanwhile {:.0} (not lent out); \
         audit: tables compared {:.0}, with a slot different {:.0} (must be 0; slots by what: {}, each must be 0), constant buffers' slots not compared {:.0}; \
         lean makes missed as not in this thread's cache (first look) {:.0}: by kind {}; of the kinds the cache keeps, {}; \
         VICTORY_SLOT_ONCE_WIDE={wide}: views made into the cache {:.0}, not (not kept) {:.0}, lean makes after {:.0}; \
         entries whose host slot was not made, by who last made it from no record: {}",
        f(sum(FR_AFRESH, FR_AFRESH_NAMES.len())),
        parts(FR_AFRESH, &FR_AFRESH_NAMES),
        parts(FR_TEMPLATE, &FR_TEMPLATE_NAMES),
        f(sum(FR_AGAIN, FR_AGAIN_NAMES.len())),
        parts(FR_AGAIN, &FR_AGAIN_NAMES),
        f(n[FR_REUSE_HITS]),
        f(n[FR_REUSE_SLOTS]),
        f(n[FR_REUSE_OTHER_PART]),
        f(n[FR_REUSE_REWRITTEN]),
        f(n[FR_AUDIT_COMPARED]),
        f(n[FR_AUDIT_DIFFERS]),
        parts(FR_AUDIT_SLOTS, &FR_AUDIT_NAMES),
        f(n[FR_AUDIT_CONSTANTS]),
        f(sum(MISS_KIND, MISS_KIND_NAMES.len())),
        parts(MISS_KIND, &MISS_KIND_NAMES),
        parts(MISS_WHERE, &MISS_WHERE_NAMES),
        f(n[WIDE_FILLED]),
        f(n[WIDE_NOT_FILLED]),
        f(n[WIDE_MADE]),
        parts(UNMADE, &UNMADE_NAMES),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_places_counted_do_not_overlap() {
        assert_eq!(ENTRY_NOT_MADE + NOT_MADE.len(), ENTRY_NO_MEMO);
        assert_eq!(EPOCH, BINDS_WIDE + 1);
        assert_eq!(why::PLACED + 1, EPOCH_NAMES.len());
        assert_eq!(TIMED_NAMES.len(), TIMED);
        assert!(T_INDIRECT < TIMED);
        // Round 26's counts after the epoch's, before the times.
        assert_eq!(CBV_QUICK, EPOCH + EPOCH_NAMES.len());
        assert_eq!(EP_TABLE_MOVED + 1, R27);
        assert!(T_GROUP_MEMO < TIMED && T_KEPT_ENTRY > T_INDIRECT);
        // Round 27's after round 26's, before the times.
        assert_eq!(SO_QUICK, R27);
        assert_eq!(SO_MISSED, SO_REFUSED + SO_REFUSED_NAMES.len());
        assert_eq!(SO_DEFERRED, SO_MISSED + SO_MISSED_NAMES.len());
        assert_eq!(CBV_AGAIN + 1, R28);
        // Round 28's after round 27's, before the times.
        assert_eq!(FR_AFRESH, R28);
        assert_eq!(FR_TEMPLATE, FR_AFRESH + crate::draw::FRESH_WHYS);
        assert_eq!(FR_REUSE_HITS, FR_AGAIN + FR_AGAIN_NAMES.len());
        assert_eq!(MISS_WHERE, MISS_KIND + MISS_KIND_NAMES.len());
        assert_eq!(UNMADE + UNMADE_NAMES.len(), TIMES);
        assert_eq!(crate::descriptor::host::Unmade::Stale as usize + 2, UNMADE_NAMES.len());
        assert!(SO_AUDIT_RACED < SO_AUDIT_UNMADE);
        assert!(SO_DRAIN_WAIT_TICKS < SO_AUDIT_COMPARED);
        assert!(T_SLOT_MADE < TIMED && T_SLOT_ONCE > T_GROUP_MEMO);
    }

    #[test]
    fn round_27_part_names_every_switch_and_reason() {
        use crate::descriptor::host::{SlotMissed, SlotRefused};
        let n = vec![0u64; COUNT];
        let part = r27_part(&n, 1.0, 3e9);
        for name in ["VICTORY_WC_ORDER=", "VICTORY_SLOT_ONCE=", "VICTORY_SLOT_DEFER=", "VICTORY_FRESH_ROOM=", "must be 0"] {
            assert!(part.contains(name), "{part}");
        }
        // Every reason has its name.
        assert_eq!(SlotRefused::Spanned as usize + 1, SO_REFUSED_NAMES.len());
        assert_eq!(SlotMissed::NotLean as usize + 1, SO_MISSED_NAMES.len());
    }

    #[test]
    fn round_28_part_names_every_switch_and_reason() {
        let mut n = vec![0u64; COUNT];
        // Two frames: three tables afresh past the host heap, one with its
        // constant buffers not in place; one gone through again first found.
        n[FR_AFRESH + 9] = 6;
        n[FR_AFRESH + crate::port_cbv::Afresh::NotInPlace as usize] = 2;
        n[FR_AGAIN + 3] = 2;
        n[MISS_KIND + 2] = 10;
        n[MISS_WHERE + 2] = 4;
        let part = r28_part(&n, 2.0);
        for name in ["VICTORY_FRESH_REUSE=", "VICTORY_SLOT_ONCE_WIDE=", "must be 0"] {
            assert!(part.contains(name), "{part}");
        }
        assert!(part.contains("fresh tables made in dynamic slots 4, because"), "{part}");
        assert!(part.contains("no constant buffers, slots past the host heap 3"), "{part}");
        assert!(part.contains("a constant buffer not in place 1"), "{part}");
        assert!(part.contains("found made and gone through again 1, because"), "{part}");
        assert!(part.contains("texture views (not kept) 5"), "{part}");
        assert!(part.contains("made in another thread's cache 2"), "{part}");
        // `Afresh`'s whys are the first of the names, in its order.
        assert_eq!(crate::port_cbv::Afresh::Span as usize, 7);
        assert!(FR_AFRESH_NAMES[7].contains("past the host heap"));
    }

    #[test]
    fn round_26_part_names_every_switch() {
        let n = vec![0u64; COUNT];
        let part = r26_part(&n, 1.0);
        for name in ["VICTORY_CBV_KEPT=", "VICTORY_GROUP_MEMO=", "VICTORY_EPOCH_SCOPE="] {
            assert!(part.contains(name), "{part}");
        }
    }

    #[test]
    fn a_thread_counts_and_samples_one_call_in_sixteen() {
        // (Counts of this thread only: other tests' threads keep theirs.)
        HERE.with(|h| {
            let before = h.counts[TIMES + 3 * T_MIRROR].get() + COUNTS[TIMES + 3 * T_MIRROR].load(Relaxed);
            let mut sampled = 0;
            for _ in 0..32 {
                if start(T_MIRROR).is_some() {
                    sampled += 1;
                }
            }
            assert_eq!(sampled, 2);
            let after = h.counts[TIMES + 3 * T_MIRROR].get() + COUNTS[TIMES + 3 * T_MIRROR].load(Relaxed);
            assert!(after >= before + 32);
        });
    }
}
