//! Title memory whose shader writes stay on the card, by a general rule
//! (`VICTORY_CARD_OWNS_ALL=1`; off by default): the third stage of
//! "shader-written ranges belong to the card"
//! (`D:\victory-runs\research\cpu-missing-fable.md`, change 1), after the
//! fixed list of `crate::cardowns`.
//!
//! A range a list declares written by its shaders, in a host copy in the
//! card's memory, is not snapshotted, compared, fetched or landed: the card's
//! copy is the truth for those bytes, and title memory keeps what it had. What
//! the title's CPU writes there still goes up, the dwords it changed only
//! ([`kept_parts`]). Unlike the fixed list no address is named: every
//! declared range is taken, in units of 64 KiB of title memory (cut to the
//! copy's whole pages), unless
//!
//! - the unit is on the kept list, "the CPU reads it" ([`Kind::Kept`]): title
//!   addresses, seeded from a file of earlier runs (`card-reads.txt` in the
//!   title's folder of ours, `%LOCALAPPDATA%\revictory\data\<title id>`;
//!   `VICTORY_CARD_READS_FILE=<path>` another, `0` none) and added to as
//!   reads are found;
//! - another host copy lies over it ([`crate::shadow::others_over`]): that
//!   copy would neither see the shaders' writes nor have them landed. Owned
//!   is per title range, by one copy; a copy that comes over an owned range
//!   later takes it back to the old path (both copies, from then on);
//! - its pages cannot all get the read guard (`crate::landreads`): memory
//!   that is not plain read-write, or not watched by the kernel.
//!
//! The read guard is the net. A read of an owned unit by the title's code
//! (or a library's) faults; the fault waits (`VICTORY_CARD_OWNS_ALL_WAIT_MS`,
//! 250 ms at most) while a thread of ours fetches what the card holds of
//! that unit, behind everything sent to the card so far, into title memory
//! (`Host::card_fetch_locked`), and the read is made again: it sees the
//! card's bytes. The unit is then the title's memory again for the rest of
//! the run (declared as any written range: the next submissions declare it
//! whatever their lists say, for lists translated before), and kept on the
//! list. Steps of ours done on the CPU that read title memory (a buffer copy,
//! a fill of upload memory, a texture's upload, a copy at its place) do the
//! same before they run, in the submission (`Host::card_all_reads`). Other
//! reads by code of ours are counted and told, not fetched for (as
//! `crate::cardowns` tells them): they may hold what the fetch needs.
//!
//! With the diagnostics build `VICTORY_AB=<s>,VICTORY_CARD_OWNS_ALL` turns
//! the rule on and off by phases (naming it there is enough); a phase off
//! gives every owned unit back (fetched whole with the next submission).
//! `VICTORY_CARD_OWNS` keeps working beside it: its listed ranges are cut
//! first.
//!
//! Refreshes of a copy the rule leaves memory of on the card take only the
//! dwords the title changed in that memory ([`kept_parts`]), and copy the
//! rest of the copy as any copy's. (Round 7: with the whole copy taken by
//! dwords, as `crate::cardowns` does its copies, the copies in the card's
//! memory took 7.6 ms a frame instead of 1.0, threads together, for the same
//! 5.8 MB: the rule's copies are the ones the title refreshes.)
//!
//! A unit the title's CPU writes (a write fault on our guard) in `n` of the
//! last 64 frames leaves the rule for good
//! (`VICTORY_CARD_OWNS_ALL_LEAVE_WRITES=<n>`, 32 by default, 0 never; round
//! 12's rule, a unit such a refresh takes or the CPU writes in `n` of 64:
//! `VICTORY_CARD_OWNS_ALL_LEAVE_N=<n>`): kept for the rest of the run, its
//! guard taken off, and once the card's bytes are in taken as any copy's
//! memory (round 8: some runs refreshed 10 MB a frame of the rule's memory
//! so, 50 ms a frame, threads together). The units leaving in a frame go as
//! one batch, [`leave_most`] at most (the rest wait, owned), joined into
//! runs, fetched whole with the next submission as a give-back is: nothing
//! fetches for them under the submission lock. They stay owned and guarded
//! until that fetch is in title memory ([`State::leave_landed`]; round 13
//! before this: kept and unguarded at once, before the fetch). (Round 12,
//! `VICTORY_CARD_OWNS_ALL_LEAVE_BY=fetcher`: each fetched first by the
//! thread that fetches for reads.) Such a unit is not written to the kept
//! list's file, and lines of earlier runs that say so are not read: kept by
//! its copy's length and offset, every copy of that length kept it in every
//! later run, and the owned memory shrank from run to run (round 12: 197 MB
//! to 53 MB in some 20 runs). What the CPU read is written and read as ever.
//!
//! View memory (`MEM_MAPPED`) is not owned (`VICTORY_CARD_OWNS_ALL_VIEWS=1`:
//! it is, as in round 8): `crate::watch` sees the title's writes there by
//! making whole 64 KiB blocks read-only, which our read guard on a block's
//! first page makes fail (the old protection is not plain read-write), so the
//! block is told as written at every asking, and refreshed, for good; and a
//! block made read-only over our guarded pages loses their guard.
//!
//! A refresh of the rule's memory takes the read guards off it a stretch at
//! a time and puts them back after (`crate::landreads::open_for_refresh`;
//! `VICTORY_CARD_OWNS_ALL_OPEN=0`: a fault a page, as in round 8; never with
//! view memory owned); by default once for all of a copy's refresh
//! ([`open_once`]).
//!
//! What is given back (read, another copy over it, the A/B phase off, left)
//! is refreshed as any copy's memory once the give-back is in: fetched, or
//! no longer declared with the submissions and nothing of it still to land
//! ([`plain_back`]; round 12: only units that left, once fetched).
//!
//! The kept list's lines name a range by the length of its copy and the
//! offset in it (`<copy bytes>:<offset>+<bytes> <why>`): title memory lies
//! at other addresses in other runs. Lines by address (`<address>+<bytes>`)
//! are still read, and taken by address.
//!
//! A declaration over memory that is all decided (owned by its copy, kept,
//! or refused with time left) is cut from the stretches published at each
//! change ([`DECIDED_NOW`], [`settled`]), without the state's lock; the lock
//! only where something is to be decided or undone ([`sort_out`]).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, Weak};
use std::time::Instant;

use crate::landreads::{Event, Who};
use crate::shadow::Shadow;

/// The unit of ownership: 64 KiB of title memory (as the card's compare
/// cuts pieces), cut to a copy's whole pages.
const BLOCK: u64 = 64 << 10;
const PAGE: u64 = 4096;

/// How many frames after a give-back its unit is declared with every
/// submission: lists translated before are submitted that much later at most.
const BACK_FRAMES: u64 = 3;

/// How long a refusal holds before the unit is looked at again, and how
/// often the owned units are looked through (copies gone, copies come).
const RECHECK_FRAMES: u64 = 300;

/// Room for reads waiting for a fetch, and for the read sites told (the
/// fault handler does not allocate).
const WANTS: usize = 64;
const SITES: usize = 64;

/// The kept list's file in the title's folder of ours.
const FILE_NAME: &str = "card-reads.txt";

/// `VICTORY_CARD_OWNS_ALL=1`, or `VICTORY_CARD_CLASS=1` ([`class_rule`]).
fn configured() -> bool {
    std::env::var_os("VICTORY_CARD_OWNS_ALL").is_some_and(|v| v == "1") || class_rule()
}

/// `VICTORY_CARD_CLASS=1` (`crate::cardclass`, round 29b): the rule is in
/// force with the title's buffer classes as what it may own. A declared range
/// is owned only where it lies in the whole pages of a buffer the title's
/// creation call made card-owned; the rest of it is kept ([`KeptBy::Class`])
/// until a buffer is made there ([`class_made`]). No kept list's file is read
/// or written ([`file`]): a buffer read on the CPU is fetched whole and made
/// readback, and its creation site with it (`crate::cardclass`). Memory the
/// title's CPU keeps writing leaves the rule sooner ([`leave_rule`]).
pub(crate) fn class_rule() -> bool {
    crate::cardclass::drives()
}

/// [`class_rule`] with no read protection (`VICTORY_CARD_CLASS=bare`, unsafe,
/// for measurement only): owned memory has no guard, and the steps of ours
/// that read it get no fetch first.
pub(crate) fn unprotected() -> bool {
    class_rule() && !crate::cardclass::protects()
}

/// The switch's number among those `VICTORY_AB` changes, if it is one.
#[cfg(feature = "diagnostics")]
fn ab_bit() -> Option<u32> {
    static BIT: OnceLock<Option<u32>> = OnceLock::new();
    *BIT.get_or_init(|| crate::ab::bit("VICTORY_CARD_OWNS_ALL"))
}

#[cfg(not(feature = "diagnostics"))]
fn ab_bit() -> Option<u32> {
    None
}

/// Whether the rule was asked for (by its switch, or by `VICTORY_AB`) and
/// can be had: it needs the copies of our own (`crate::safecopy`), as the
/// read guard does.
fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !configured() && ab_bit().is_none() {
            return false;
        }
        let on = crate::safecopy::on();
        if class_rule() {
            tracing::info!(
                "the general rule of VICTORY_CARD_OWNS_ALL runs for VICTORY_CARD_CLASS=1: it owns the title's card-owned buffers \
                 only (their whole pages), keeps no list in a file, and nothing leaves it for being written by the CPU; a buffer read \
                 by the title is fetched whole first and becomes readback{}",
                if on { "" } else { " (off: VICTORY_SAFE_COPY=0)" }
            );
        }
        tracing::info!(
            "shader writes left on the card by a general rule (VICTORY_CARD_OWNS_ALL){}: {}",
            if ab_bit().is_some() { ", on and off by the phases of VICTORY_AB" } else { "" },
            if on {
                format!(
                    "units of 64 KiB, read guard on each; a read by the title waits up to {} ms for the card's bytes \
                     (VICTORY_CARD_OWNS_ALL_WAIT_MS); kept list {}; {}; leaving {}; view memory {} (VICTORY_CARD_OWNS_ALL_VIEWS); \
                     refreshes take the guards off {} (VICTORY_CARD_OWNS_ALL_OPEN, VICTORY_CARD_OWNS_ALL_OPEN_ONCE); memory given \
                     back {} (VICTORY_CARD_OWNS_ALL_PLAIN_BACK)",
                    wait().as_millis(),
                    file().map_or_else(|| "none (VICTORY_CARD_READS_FILE=0, or no title folder)".to_string(), |p| p.display().to_string()),
                    leave_text(),
                    if leave_by_fetcher() {
                        "fetched first, a unit at a time, by the thread that fetches for reads (VICTORY_CARD_OWNS_ALL_LEAVE_BY=fetcher)"
                            .to_string()
                    } else {
                        format!(
                            "as one batch a frame, {} units at most (VICTORY_CARD_OWNS_ALL_LEAVE_MOST), fetched whole with the next \
                             submission (VICTORY_CARD_OWNS_ALL_LEAVE_BY)",
                            leave_most()
                        )
                    },
                    if own_views() { "owned too" } else { "not owned" },
                    if open_once() {
                        "once a refresh of a copy"
                    } else if open_stretches() {
                        "a stretch at a time"
                    } else {
                        "a fault a page"
                    },
                    if plain_back() {
                        "refreshed as any copy's memory once the give-back is in"
                    } else {
                        "taken by the dwords for good (units that left, once fetched for it: as any copy's)"
                    },
                )
            } else {
                "off: the read guard needs the copies of our own (VICTORY_SAFE_COPY=0)".to_string()
            }
        );
        if on {
            let _ = std::thread::Builder::new().name("victory-card-reads".into()).spawn(fetcher);
        }
        on
    })
}

/// Whether the rule is in force now.
pub(crate) fn on() -> bool {
    if !enabled() {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if let Some(bit) = ab_bit() {
        return crate::ab::on(bit);
    }
    true
}

/// When a unit leaves the rule ([`leave_rule`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leave {
    /// Round 12's: refreshed by the dwords that changed, or written by the
    /// title's CPU, in `n` of the last 64 frames (`VICTORY_CARD_OWNS_ALL_LEAVE_N`).
    Touched(u32),
    /// Round 13's: written by the title's CPU (a write fault on our guard)
    /// in `n` of the last 64 frames (`VICTORY_CARD_OWNS_ALL_LEAVE_WRITES`).
    /// (A refresh by the dwords is no write: round 12's counted one whether
    /// or not a byte had changed.)
    Written(u32),
}

impl Leave {
    /// In how many frames (0: never).
    fn n(self) -> u32 {
        match self {
            Leave::Touched(n) | Leave::Written(n) => n,
        }
    }
}

/// `VICTORY_CARD_OWNS_ALL_LEAVE_N=<n>` set: round 12's rule, `n` of 64 (0:
/// never, as in round 8). Else `VICTORY_CARD_OWNS_ALL_LEAVE_WRITES=<n>`:
/// write faults in `n` of 64 (32 by default; 0: never).
fn leave_rule() -> Leave {
    static RULE: OnceLock<Leave> = OnceLock::new();
    *RULE.get_or_init(|| {
        let n = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u32>().ok()).map(|n| n.min(64));
        // [`class_rule`] (round 29b, after the review of round 29): memory of
        // a card-owned buffer the title's CPU keeps writing leaves the rule
        // as any unit does, sooner (8 of 64 frames unless the switch says),
        // instead of being refreshed by its dwords behind guards set again
        // every frame. Without guards (`bare`) no write faults: a unit
        // refreshed with a changed dword in 8 of 64 frames leaves.
        if class_rule() {
            let writes = n("VICTORY_CARD_OWNS_ALL_LEAVE_WRITES").unwrap_or(8);
            return if unprotected() { Leave::Touched(n("VICTORY_CARD_OWNS_ALL_LEAVE_N").unwrap_or(8)) } else { Leave::Written(writes) };
        }
        match n("VICTORY_CARD_OWNS_ALL_LEAVE_N") {
            Some(n) => Leave::Touched(n),
            None => Leave::Written(n("VICTORY_CARD_OWNS_ALL_LEAVE_WRITES").unwrap_or(32)),
        }
    })
}

/// `VICTORY_CARD_OWNS_ALL_LEAVE_BY=fetcher`: units leave as in round 12,
/// each fetched first by the thread that fetches for reads (the submission
/// lock taken and the card waited for, 32 wants a frame at most). Else (the
/// default) those leaving in a frame go as one batch, [`leave_most`] units
/// at most (the rest wait, owned), joined into runs: given back as a copy
/// over them gives back, fetched whole with the next submission (its own
/// fetch, [`give_back`]), no fetch of their own; owned and guarded until
/// that is in ([`State::leave_batch`], [`State::leave_landed`]).
fn leave_by_fetcher() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_CARD_OWNS_ALL_LEAVE_BY").is_ok_and(|v| v.trim() == "fetcher"))
}

/// `VICTORY_CARD_OWNS_ALL_LEAVE_MOST=<units>`: how many units leave in one
/// frame at most by the batch (16, 1 MB, by default; at least 1).
fn leave_most() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_CARD_OWNS_ALL_LEAVE_MOST").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(16usize).max(1))
}

/// `VICTORY_CARD_OWNS_ALL_PLAIN_BACK=0`: memory the rule ever kept and gave
/// back stays on the refreshes by the dwords that changed for the rest of
/// the run (round 12; only units that left went back once fetched). Else
/// (the default) what is given back is refreshed as any copy's memory once
/// the give-back is in: at once if it was fetched, else once it is no longer
/// declared with the submissions and no landing of it is still to come
/// ([`State::plain`]). What is owned again by then keeps the dwords.
fn plain_back() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_OWNS_ALL_PLAIN_BACK").is_none_or(|v| v != "0"))
}

/// `VICTORY_CARD_OWNS_ALL_VIEWS=1`: view memory is owned too (round 8).
fn own_views() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_OWNS_ALL_VIEWS").is_some_and(|v| v == "1"))
}

/// Whether a refresh takes the read guards off a stretch at a time
/// (`VICTORY_CARD_OWNS_ALL_OPEN=0`: not). Never with view memory owned: a
/// run guarded again as one would go over `crate::watch`'s read-only blocks.
fn open_stretches() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !own_views() && std::env::var_os("VICTORY_CARD_OWNS_ALL_OPEN").is_none_or(|v| v != "0"))
}

/// A refresh is about to take `[from, to)` of memory the rule keeps by the
/// dwords that changed ([`kept_parts`]): the read guards there come off a
/// stretch at a time, and go back on when what this returns ends
/// ([`open_stretches`]).
pub(crate) fn open_for_refresh(from: usize, to: usize) -> Option<crate::landreads::Opened> {
    open_stretches().then(|| crate::landreads::open_for_refresh(from, to))
}

/// `VICTORY_CARD_OWNS_ALL_OPEN_ONCE=0`: a refresh of a copy opens the read
/// guards once a part of it, as in round 12 (144 openings a frame). Else
/// (the default, with [`open_stretches`]) once for all its parts
/// ([`open_for_refresh_all`]), the runs not cut at 64 KiB: the guards stay
/// off for the whole refresh of the copy instead of each part's, and a
/// title read of those pages meanwhile is not seen, the kind of exposure
/// each part's opening has today.
pub(crate) fn open_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| open_stretches() && std::env::var_os("VICTORY_CARD_OWNS_ALL_OPEN_ONCE").is_none_or(|v| v != "0"))
}

/// [`open_for_refresh`] of `ranges` (in order) at once ([`open_once`]).
pub(crate) fn open_for_refresh_all(ranges: &[(usize, usize)]) -> crate::landreads::Opened {
    crate::landreads::open_for_refresh_all(ranges)
}

/// Whether title memory at `at` is view memory (`MEM_MAPPED`).
fn mapped(at: u64) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a query of an address.
    let n = unsafe { VirtualQuery(at as usize as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    n != 0 && info.Type == MEM_MAPPED
}

/// Which of the 64 frames up to its last something happened in: bit `k` the
/// frame `last - k`.
#[derive(Default, Clone, Copy, Debug)]
struct Window {
    last: u64,
    mask: u64,
}

impl Window {
    /// It happened in `frame` (an earlier frame told late is put in its
    /// place).
    fn add(&mut self, frame: u64) {
        if self.mask == 0 {
            *self = Window { last: frame, mask: 1 };
        } else if frame >= self.last {
            let gap = frame - self.last;
            self.mask = if gap >= 64 { 1 } else { self.mask << gap | 1 };
            self.last = frame;
        } else if self.last - frame < 64 {
            self.mask |= 1 << (self.last - frame);
        }
    }

    /// The frames of the 64 up to `frame` it happened in: bit `k` the frame
    /// `frame - k`.
    fn at(&self, frame: u64) -> u64 {
        match frame.checked_sub(self.last) {
            Some(gap) if gap < 64 => self.mask << gap,
            Some(_) => 0,
            // (Asked of a frame before its last: what is not after it.)
            None if self.last - frame < 64 => self.mask >> (self.last - frame),
            None => 0,
        }
    }
}

/// Whether a unit leaves the rule by `rule` ([`leave_rule`]; 0 frames:
/// never) at `frame`: round 12's, refreshed by the dwords that changed or
/// written by the title's CPU in `n` of the 64 frames up to `frame`; round
/// 13's, written in `n` of them. If so, in how many it was refreshed, and
/// written.
fn leaves(rule: Leave, refreshed: &Window, written: &Window, frame: u64) -> Option<(u32, u32)> {
    let (r, w) = (refreshed.at(frame), written.at(frame));
    let n = rule.n();
    if n == 0 {
        return None;
    }
    let met = match rule {
        Leave::Touched(_) => (r | w).count_ones() >= n,
        Leave::Written(_) => w.count_ones() >= n,
    };
    met.then(|| (r.count_ones(), w.count_ones()))
}

/// [`leave_rule`] in words, for the lines.
fn leave_text() -> String {
    match leave_rule() {
        Leave::Touched(0) | Leave::Written(0) => "no unit leaves (VICTORY_CARD_OWNS_ALL_LEAVE_N / _LEAVE_WRITES: 0)".to_string(),
        Leave::Touched(n) => {
            format!("a unit refreshed by the dwords or written by the CPU in {n} of 64 frames leaves (VICTORY_CARD_OWNS_ALL_LEAVE_N)")
        }
        Leave::Written(n) => {
            format!("a unit written by the CPU (a write fault) in {n} of 64 frames leaves (VICTORY_CARD_OWNS_ALL_LEAVE_WRITES)")
        }
    }
}

/// How long a read by the title waits for the card's bytes.
fn wait() -> std::time::Duration {
    static MS: OnceLock<u64> = OnceLock::new();
    let ms = *MS.get_or_init(|| {
        std::env::var("VICTORY_CARD_OWNS_ALL_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(250u64).min(5000)
    });
    std::time::Duration::from_millis(ms)
}

/// The title's folder of ours (`lib.rs`'s `note_title_data`).
static TITLE_DATA: OnceLock<PathBuf> = OnceLock::new();

pub(crate) fn title_data(dir: &Path) {
    let _ = TITLE_DATA.set(dir.to_path_buf());
}

/// The kept list's file, if there is one (none for [`class_rule`]).
fn file() -> Option<&'static Path> {
    static FILE: OnceLock<Option<PathBuf>> = OnceLock::new();
    FILE.get_or_init(|| match std::env::var_os("VICTORY_CARD_READS_FILE") {
        _ if class_rule() => None,
        Some(v) if v == "0" => None,
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => TITLE_DATA.get().map(|d| d.join(FILE_NAME)),
    })
    .as_deref()
}

/// Whether a kept list's line is one of a unit that left the rule for being
/// refreshed or written often ([`leave_rule`]): its why (after the range) says
/// so. Such lines are not read: the unit was kept for its run only.
fn left_by_rule(line: &str) -> bool {
    let why = line.split_once(char::is_whitespace).map_or("", |(_, why)| why.trim_start());
    why.starts_with("refreshed by the dwords that changed") || why.starts_with("written by the CPU in")
}

/// A kept list's text as read ([`parse_list`]).
#[derive(Default, Debug)]
struct Loaded {
    /// The ranges by address (lines `<address>+<bytes>`).
    by_address: Vec<(u64, u64)>,
    /// The ranges by a copy's length (lines `<copy bytes>:<offset>+<bytes>`).
    keyed: HashMap<u64, Vec<(u64, u64)>>,
    /// Lines with a range; of them, those not read for being a leave of the
    /// rule's ([`left_by_rule`]), and those of a range an earlier line named
    /// already (read once).
    lines: usize,
    ignored: usize,
    duplicates: usize,
}

/// Reads a kept list's text: lines `<copy bytes>:<offset>+<bytes>` and
/// `<address>+<bytes>` (hex with `0x`, or decimal) and what follows them
/// (why); `#` begins a comment. Lines of units that left the rule
/// ([`left_by_rule`]) are counted and left out, a range named again is read
/// once, and what cannot be read is left out. The ranges in order, those that
/// overlap joined.
fn parse_list(text: &str) -> Loaded {
    let mut out = Loaded::default();
    let mut seen: std::collections::HashSet<(Option<u64>, u64, u64)> = std::collections::HashSet::new();
    let mut by_address: Vec<(u64, u64)> = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        // (Keyed: `<copy bytes>:<offset>+<bytes>`; else by address.)
        let (size, rest) = match range.split_once(':') {
            Some((size, rest)) => match crate::cardowns::number(size) {
                Some(size) => (Some(size), rest),
                None => continue,
            },
            None => (None, range),
        };
        let Some((at, len)) = rest.split_once('+') else {
            continue;
        };
        let (Some(at), Some(len)) = (crate::cardowns::number(at), crate::cardowns::number(len)) else {
            continue;
        };
        let end = size.unwrap_or(1 << 48);
        let Some(to) = at.checked_add(len).filter(|&to| len > 0 && to <= end) else {
            continue;
        };
        out.lines += 1;
        if left_by_rule(line) {
            out.ignored += 1;
            continue;
        }
        if !seen.insert((size, at, to)) {
            out.duplicates += 1;
            continue;
        }
        match size {
            Some(size) => out.keyed.entry(size).or_default().push((at, to)),
            None => by_address.push((at, to)),
        }
    }
    by_address.sort_unstable();
    for (from, to) in by_address {
        match out.by_address.last_mut() {
            Some(last) if from < last.1 => last.1 = last.1.max(to),
            _ => out.by_address.push((from, to)),
        }
    }
    for ranges in out.keyed.values_mut() {
        ranges.sort_unstable();
        let mut joined: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for &(from, to) in ranges.iter() {
            match joined.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => joined.push((from, to)),
            }
        }
        *ranges = joined;
    }
    out
}

/// The lines of a kept list's text by a copy's length ([`kept_line`]):
/// per copy length, the offset ranges (from, to) in order, those that
/// touch or overlap joined. Lines `<copy bytes>:<offset>+<bytes>` and what
/// follows them; a range past its copy's end is left out, as is what cannot
/// be read, and lines of units that left the rule ([`parse_list`]).
#[cfg(test)]
fn parse_keyed(text: &str) -> HashMap<u64, Vec<(u64, u64)>> {
    parse_list(text).keyed
}

/// A kept list's line for title memory `[from, to)` of a copy at `start`,
/// `size` bytes: by the copy's length and the offset in it, the address
/// after why (for the reader; not read back).
fn kept_line(start: u64, size: u64, from: u64, to: u64, why: &str) -> String {
    format!("{size:#x}:{:#x}+{:#x} {why} (at {from:#x})", from - start, to - from)
}

/// Whether offsets `[from, to)` of a copy meet one of `lines` (offset
/// ranges of copies of its length, in order and apart, [`parse_list`]).
fn keyed_meets(lines: &[(u64, u64)], from: u64, to: u64) -> bool {
    let i = lines.partition_point(|&(_, b)| b <= from);
    lines.get(i).is_some_and(|&(a, _)| a < to)
}

/// The ranges of a kept list's text by address (from, to), in order, those
/// that overlap joined: lines `<address>+<bytes>` and what follows them
/// ([`parse_list`]; lines by a copy's length are left out here).
#[cfg(test)]
fn parse_kept(text: &str) -> Vec<(u64, u64)> {
    parse_list(text).by_address
}

/// What is decided of a stretch of title memory.
#[derive(Clone, Debug)]
enum Kind {
    /// Shaders' writes stay on the card, in this copy (by its number).
    Owned { copy: Weak<Shadow>, id: u64 },
    /// Not owned (another copy lies over it, its pages cannot all be
    /// guarded): looked at again from frame `until` on.
    Refused { until: u64 },
    /// Kept: the old path, for the run (by why: [`KeptBy`]).
    Kept(KeptBy),
}

/// Why a stretch is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeptBy {
    /// The kept list's file ("the CPU reads it", in an earlier run).
    File,
    /// Read on the CPU in this run (by the title, or a step of ours): on
    /// the file from now on.
    Read,
    /// Left the rule in this run for being refreshed or written often
    /// ([`leave_rule`]): for this run only, not on the file.
    Left,
    /// No card-owned buffer's whole page ([`class_rule`]): until a buffer
    /// is made there ([`class_made`]); not on the file.
    Class,
}

fn owned_id(kind: &Kind) -> Option<u64> {
    match kind {
        Kind::Owned { id, .. } => Some(*id),
        _ => None,
    }
}

/// Whether two stretches that touch are one: owned by one copy, or kept for
/// one reason (with [`kept_join`]).
fn one(a: &Kind, b: &Kind) -> bool {
    match (a, b) {
        (Kind::Owned { id: x, .. }, Kind::Owned { id: y, .. }) => x == y,
        (Kind::Kept(x), Kind::Kept(y)) => x == y && kept_join(),
        _ => false,
    }
}

/// Whether kept stretches of one reason that touch are one stretch (round
/// 12; `VICTORY_CARD_OWNS_ALL_KEPT_JOIN=0`: each stays as it was set, as in
/// round 11, for an A/B of the round 12 hangs at load-in). What is decided
/// is the same either way; only how many stretches say it.
fn kept_join() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_OWNS_ALL_KEPT_JOIN").is_none_or(|v| v != "0"))
}

#[derive(Debug)]
struct Run {
    to: u64,
    kind: Kind,
}

/// Stretches of title memory and what is decided of them: apart from one
/// another, by first address. Owned stretches of one copy that touch are one,
/// and kept stretches of one reason (a copy's kept units one by one were
/// a stretch each: some 190 to a 12 MB copy, every declaration walking them).
#[derive(Default)]
struct Runs(BTreeMap<u64, Run>);

impl Runs {
    /// The stretches that meet `[from, to)` (`from < to`), in order: first
    /// address, end, what.
    fn meeting_iter(&self, from: u64, to: u64) -> impl Iterator<Item = (u64, u64, &Kind)> {
        let first = match self.0.range(..=from).next_back() {
            Some((&at, run)) if run.to > from => at,
            _ => from,
        };
        self.0.range(first..to.max(first)).map(|(&at, run)| (at, run.to, &run.kind))
    }

    /// [`Runs::meeting_iter`], taken.
    fn meeting(&self, from: u64, to: u64) -> Vec<(u64, u64, Kind)> {
        self.meeting_iter(from, to).map(|(a, b, kind)| (a, b, kind.clone())).collect()
    }

    /// Whether anything is decided of `[from, to)` (`from < to`).
    fn meets(&self, from: u64, to: u64) -> bool {
        self.meeting_iter(from, to).next().is_some()
    }

    /// The owned stretch that holds `at`: its first address and itself.
    fn owned_at(&self, at: u64) -> Option<(u64, &Run)> {
        self.0
            .range(..=at)
            .next_back()
            .filter(|(_, run)| run.to > at && matches!(run.kind, Kind::Owned { .. }))
            .map(|(&from, run)| (from, run))
    }

    /// A stretch across `at` becomes two there.
    fn split_at(&mut self, at: u64) {
        let Some((&from, run)) = self.0.range(..at).next_back() else {
            return;
        };
        if run.to <= at {
            return;
        }
        let tail = Run { to: run.to, kind: run.kind.clone() };
        if let Some(run) = self.0.get_mut(&from) {
            run.to = at;
        }
        self.0.insert(at, tail);
    }

    /// `[from, to)` is `kind` from here on (`None`: nothing is decided of it).
    fn set(&mut self, from: u64, to: u64, kind: Option<Kind>) {
        if from >= to {
            return;
        }
        self.split_at(from);
        self.split_at(to);
        let inside: Vec<u64> = self.0.range(from..to).map(|(&at, _)| at).collect();
        for at in inside {
            self.0.remove(&at);
        }
        if let Some(kind) = kind {
            self.0.insert(from, Run { to, kind });
            self.join(from);
        }
    }

    /// The stretch at `at` and those that touch it and are one with it
    /// ([`one`]) become one.
    fn join(&mut self, at: u64) {
        let Some((kind, to)) = self.0.get(&at).map(|run| (run.kind.clone(), run.to)) else {
            return;
        };
        if matches!(kind, Kind::Refused { .. }) {
            return;
        }
        if let Some(next_to) = self.0.get(&to).filter(|next| one(&next.kind, &kind)).map(|next| next.to) {
            self.0.remove(&to);
            if let Some(run) = self.0.get_mut(&at) {
                run.to = next_to;
            }
        }
        let before = self.0.range(..at).next_back().filter(|(_, run)| run.to == at && one(&run.kind, &kind)).map(|(&from, _)| from);
        if let Some(from) = before
            && let Some(run) = self.0.remove(&at)
            && let Some(first) = self.0.get_mut(&from)
        {
            first.to = run.to;
        }
    }

    /// The owned stretches: first address, end, copy.
    fn owned(&self) -> Vec<(u64, u64, Weak<Shadow>)> {
        self.0
            .iter()
            .filter_map(|(&from, run)| match &run.kind {
                Kind::Owned { copy, .. } => Some((from, run.to, copy.clone())),
                _ => None,
            })
            .collect()
    }
}

/// What is to be given back, per copy: the title range, until which frame
/// it is declared with every submission, and whether the first submission
/// after it has been asked to fetch it whole (or needs not: it was fetched).
struct Back {
    copy: Weak<Shadow>,
    from: u64,
    to: u64,
    until: u64,
    whole_asked: bool,
    /// The number of the submission that fetches it whole (0: none yet,
    /// `crate::host::submissions`): its bytes are in title memory once that
    /// one has finished.
    asked_in: u64,
    /// Units leaving by the batch ([`State::leave_batch`]), still owned by
    /// the copy of this number and guarded until the whole fetch is in
    /// ([`State::leave_landed`]); declared with every submission until then.
    leaving: Option<u64>,
}

struct State {
    runs: Runs,
    /// Reads waiting for a fetch: page, where, who. Within its room.
    wants: Vec<(u64, usize, u8)>,
    /// Reads seen, for the line: page, thread, where, who. Within its room.
    sites: Vec<(u64, u32, usize, u8)>,
    back: Vec<Back>,
    /// Kept-list lines not written to the file yet.
    to_save: Vec<String>,
    /// Ranges the file gave at the start.
    seeded: usize,
    /// The stretches changed since [`OWNED_NOW`] and [`DECIDED_NOW`] were
    /// made.
    moved: bool,
    /// Owned units (by their 64 KiB block) the title's CPU wrote, or our
    /// refreshes took by the dwords that changed.
    seen: HashMap<u64, Seen>,
    /// Since the last line, per copy: its refreshes by the dwords that
    /// changed, and write faults in its owned units.
    taken: HashMap<u64, Taken>,
    /// Per copy (by number): whether its memory is view memory.
    views: HashMap<u64, bool>,
    /// The kept list's lines by a copy's length ([`parse_list`]), and how
    /// many units they kept.
    keyed: HashMap<u64, Vec<(u64, u64)>>,
    seeded_keyed: usize,
    /// Units (by their 64 KiB block) that met the leave rule and wait for
    /// their turn in the batch ([`leave_most`] a frame), owned until then:
    /// in how many of 64 frames refreshed, written.
    leaving: BTreeMap<u64, (u32, u32)>,
    /// Given back and not fetched: refreshed as any copy's memory once the
    /// give-back is in ([`plain_back`], [`State::plain_now`]).
    plain: Vec<Plain>,
}

/// Memory given back, not fetched: its "ever kept" goes once the give-back
/// is in ([`State::plain_now`]).
struct Plain {
    copy: Weak<Shadow>,
    id: u64,
    from: u64,
    to: u64,
}

/// At most this many units in [`State::seen`].
const SEEN_MOST: usize = 4096;

/// Of an owned unit: the frames the title's CPU wrote it, the frames a
/// refresh took it by the dwords that changed, and since the last line the
/// write faults and the frames with one.
#[derive(Default)]
struct Seen {
    written: Window,
    refreshed: Window,
    faults: u64,
    frames: u64,
}

/// Of a copy, since the last line: where it is, its refreshes by the dwords
/// that changed (bytes, nanoseconds, pages compared, pages with no byte
/// changed, parts), write faults in its owned units.
#[derive(Default)]
struct Taken {
    start: u64,
    len: u64,
    bytes: u64,
    ns: u64,
    pages: u64,
    same: u64,
    parts: u64,
    faults: u64,
}

/// A refresh of the rule's memory by the dwords that changed ([`refreshed`]),
/// for the next [`frame`].
struct Take {
    id: u64,
    start: u64,
    len: u64,
    from: u64,
    to: u64,
    ns: u64,
    pages: u64,
    same: u64,
}

static TAKES: Mutex<Vec<Take>> = Mutex::new(Vec::new());
const TAKES_MOST: usize = 16384;

impl State {
    fn new() -> State {
        let mut state = State {
            runs: Runs::default(),
            wants: Vec::with_capacity(WANTS),
            sites: Vec::with_capacity(SITES),
            back: Vec::new(),
            to_save: Vec::new(),
            seeded: 0,
            moved: false,
            seen: HashMap::new(),
            taken: HashMap::new(),
            views: HashMap::new(),
            keyed: HashMap::new(),
            seeded_keyed: 0,
            leaving: BTreeMap::new(),
            plain: Vec::new(),
        };
        if let Some(path) = file()
            && let Ok(text) = std::fs::read_to_string(path)
        {
            let loaded = parse_list(&text);
            for &(from, to) in &loaded.by_address {
                state.runs.set(from, to, Some(Kind::Kept(KeptBy::File)));
                state.seeded += 1;
            }
            state.moved = state.seeded > 0;
            state.keyed = loaded.keyed;
            tracing::info!(
                "kept list of VICTORY_CARD_OWNS_ALL (the CPU reads these, their shader writes come back as ever): {} ranges by \
                 address, {} by a copy's length and the offset in it ({} copy lengths), from {}: {} lines with a range, {} of \
                 them not read (units that left the rule for being refreshed or written often: kept for their run only), {} \
                 naming a range an earlier line named (read once)",
                state.seeded,
                state.keyed.values().map(Vec::len).sum::<usize>(),
                state.keyed.len(),
                path.display(),
                loaded.lines,
                loaded.ignored,
                loaded.duplicates,
            );
        }
        state
    }

    /// Whether copy `id`'s memory (at `at`) is view memory: asked once a copy.
    fn is_view(&mut self, id: u64, at: u64) -> bool {
        if let Some(&view) = self.views.get(&id) {
            return view;
        }
        let view = mapped(at);
        if self.views.len() >= SEEN_MOST {
            self.views.clear();
        }
        self.views.insert(id, view);
        view
    }

    /// `[from, to)` of `copy` goes back to the old path, from frame `frame`
    /// on: declared with every submission for a while, and (`fetched`: not)
    /// fetched whole with the first. Not fetched and `plain`: refreshed as
    /// any copy's memory once that is in ([`State::plain_now`]). (What was
    /// fetched goes so at once, where its caller says.)
    fn give_back(&mut self, copy: &Weak<Shadow>, from: u64, to: u64, fetched: bool, frame: u64, plain: bool) {
        self.back.push(Back {
            copy: copy.clone(),
            from,
            to,
            until: frame + BACK_FRAMES,
            whole_asked: fetched,
            asked_in: 0,
            leaving: None,
        });
        if plain && !fetched && let Some(id) = copy.upgrade().map(|c| c.id()) {
            self.plain.push(Plain { copy: copy.clone(), id, from, to });
        }
    }

    /// The memory given back ([`State::plain`]) whose give-back is in: no
    /// longer declared with every submission (its whole fetch asked and its
    /// frames past), and no range shaders may write there waiting for its
    /// landing (`Shadow::writes_pending_in`: the whole fetch is declared as
    /// such a range). What of it is not owned now
    /// (owned again: it keeps the dwords) is taken as any copy's memory from
    /// here on ([`ever_remove`]). The stretches that went.
    fn plain_now(&mut self) -> u64 {
        if self.plain.is_empty() {
            return 0;
        }
        let back = &self.back;
        let mut ready: Vec<(u64, u64, u64)> = Vec::new();
        self.plain.retain(|p| {
            let Some(copy) = p.copy.upgrade() else {
                return false;
            };
            if back.iter().any(|b| b.copy.ptr_eq(&p.copy) && b.from < p.to && p.from < b.to) {
                return true;
            }
            if copy.writes_pending_in(p.from as usize, p.to as usize) {
                return true;
            }
            ready.push((p.from, p.to, p.id));
            false
        });
        let mut gone = 0;
        for (from, to, id) in ready {
            for (a, b) in not_owned_by(&self.runs, id, from, to) {
                ever_remove(a, b, id);
                gone += 1;
            }
        }
        gone
    }

    /// The leave rule's batch ([`leave_by_fetcher`] not): of the units
    /// waiting in [`State::leaving`], in order, [`leave_most`] that are still
    /// owned (what of them is owned now) and not leaving already, joined
    /// into runs per copy, are given back as a copy over them gives back:
    /// declared with every submission from the next on, fetched whole with
    /// the first. Nothing is fetched here, nor under the submission lock by
    /// another thread for them: the fetch is that submission's own. Until it
    /// is in title memory ([`State::leave_landed`]) the runs stay owned and
    /// guarded (a read of the title's meanwhile goes the way of any read of
    /// owned memory). The units and runs that began to leave.
    fn leave_batch(&mut self, frame: u64) -> (u64, u64) {
        let most = leave_most();
        // (First address, end, copy, its number.)
        let mut parts: Vec<(u64, u64, Weak<Shadow>, u64)> = Vec::new();
        let mut units = 0;
        while units < most {
            let Some((block, (r, w))) = self.leaving.pop_first() else {
                break;
            };
            if self.going_over(block, block + BLOCK) {
                continue;
            }
            let before = parts.len();
            for (a, b, kind) in self.runs.meeting_iter(block, block + BLOCK) {
                // (A copy gone is forgotten by the next look through.)
                if let Kind::Owned { copy, id } = kind
                    && copy.strong_count() > 0
                {
                    parts.push((a.max(block), b.min(block + BLOCK), copy.clone(), *id));
                }
            }
            if parts.len() > before {
                units += 1;
                COUNTS[if r >= w { GIVEN_REFRESHED } else { GIVEN_WRITTEN }].fetch_add(1, Relaxed);
            }
        }
        let runs = join_parts(parts);
        for (a, b, copy, id) in &runs {
            self.back.push(Back {
                copy: copy.clone(),
                from: *a,
                to: *b,
                until: frame + BACK_FRAMES,
                whole_asked: false,
                asked_in: 0,
                leaving: Some(*id),
            });
        }
        (units as u64, runs.len() as u64)
    }

    /// Whether a run leaving by the batch and not in yet meets `[from, to)`.
    fn going_over(&self, from: u64, to: u64) -> bool {
        self.back.iter().any(|b| b.leaving.is_some() && b.from < to && from < b.to)
    }

    /// The runs leaving by the batch whose whole fetch is in title memory:
    /// its submission's number reached by `finished` (the newest of which
    /// all before it have finished and landed, `crate::host::submissions`),
    /// so every write of the card's before it and in it is there. What of
    /// each its copy still owns is kept for the run from now on and its
    /// guards go (into `unguard`); declared with every submission for
    /// [`BACK_FRAMES`] more (a preparing that saw it owned may still be under
    /// way), then refreshed as any copy's memory ([`State::plain_now`]). The
    /// runs that went.
    fn leave_landed(&mut self, frame: u64, finished: u64, unguard: &mut Vec<(u64, u64)>) -> u64 {
        let mut done: Vec<(Weak<Shadow>, u64, u64, u64)> = Vec::new();
        for b in &mut self.back {
            let Some(id) = b.leaving else {
                continue;
            };
            if b.asked_in == 0 || finished < b.asked_in {
                continue;
            }
            b.leaving = None;
            b.until = frame + BACK_FRAMES;
            done.push((b.copy.clone(), id, b.from, b.to));
        }
        let mut went = 0;
        for (copy, id, from, to) in done {
            if copy.strong_count() == 0 {
                continue;
            }
            let parts: Vec<(u64, u64)> = self
                .runs
                .meeting_iter(from, to)
                .filter(|(_, _, kind)| owned_id(kind) == Some(id))
                .map(|(a, b, _)| (a.max(from), b.min(to)))
                .collect();
            for (a, b) in parts {
                self.runs.set(a, b, Some(Kind::Kept(KeptBy::Left)));
                self.plain.push(Plain { copy: copy.clone(), id, from: a, to: b });
                unguard.push((a, b));
                self.moved = true;
                went += 1;
            }
        }
        went
    }
}

/// Owned parts (first address, end, copy, its number) joined into runs: in
/// order by copy and address, those of one copy that touch are one.
fn join_parts(mut parts: Vec<(u64, u64, Weak<Shadow>, u64)>) -> Vec<(u64, u64, Weak<Shadow>, u64)> {
    parts.sort_unstable_by_key(|p| (p.3, p.0));
    let mut runs: Vec<(u64, u64, Weak<Shadow>, u64)> = Vec::with_capacity(parts.len());
    for p in parts {
        match runs.last_mut() {
            Some(last) if last.3 == p.3 && p.0 <= last.1 => last.1 = last.1.max(p.1),
            _ => runs.push(p),
        }
    }
    runs
}

/// The parts of `[from, to)` (in order) that copy `id` does not own by `runs`.
fn not_owned_by(runs: &Runs, id: u64, from: u64, to: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut here = from;
    for (a, b, kind) in runs.meeting_iter(from, to) {
        if owned_id(kind) != Some(id) {
            continue;
        }
        if a > here {
            out.push((here, a));
        }
        here = here.max(b.min(to));
    }
    if here < to {
        out.push((here, to));
    }
    out
}

impl State {

    /// The undecided stretch `[from, to)` of a range `copy` (number `id`;
    /// whole pages `[lo, hi)`) declares written: decided per unit. What of it
    /// is owned from now on goes into `mine`.
    #[allow(clippy::too_many_arguments)]
    fn decide(&mut self, copy: &Arc<Shadow>, id: u64, lo: u64, hi: u64, from: u64, to: u64, frame: u64, mine: &mut Vec<(u64, u64)>) {
        if class_rule() {
            self.decide_by_class(copy, id, lo, hi, from, to, frame, mine);
            return;
        }
        // The units the stretch meets that nothing is decided of yet.
        let mut units: Vec<(u64, u64)> = Vec::new();
        let mut block = from & !(BLOCK - 1);
        while block < to {
            let (a, b) = (block.max(lo), (block + BLOCK).min(hi));
            if a < b {
                if !self.runs.meets(a, b) {
                    units.push((a, b));
                } else {
                    // Part of the stretch lies in a unit something else
                    // of is decided: it stays undecided, and each
                    // declaration over it comes here again (counted).
                    COUNTS[PART_DECIDED].fetch_add(1, Relaxed);
                }
            }
            block += BLOCK;
        }
        let (Some(&(first, _)), Some(&(_, last))) = (units.first(), units.last()) else {
            return;
        };
        // (Each unit is decided below, one way or another.)
        self.moved = true;
        let refuse = |runs: &mut Runs, units: &[(u64, u64)], count: usize| {
            for &(a, b) in units {
                runs.set(a, b, Some(Kind::Refused { until: frame + RECHECK_FRAMES }));
            }
            COUNTS[count].fetch_add(units.len() as u64, Relaxed);
        };
        // Where another copy lies over a unit, the old path.
        if crate::shadow::others_over(copy, first, last) {
            let (shared, alone): (Vec<(u64, u64)>, Vec<(u64, u64)>) =
                units.iter().partition(|&&(a, b)| crate::shadow::others_over(copy, a, b));
            refuse(&mut self.runs, &shared[..], REFUSED_OTHERS);
            units = alone;
        }
        // On the kept list by the copy's length and the offset in it.
        let (start, size) = copy.span();
        if let Some(lines) = self.keyed.get(&size) {
            let (kept, rest): (Vec<(u64, u64)>, Vec<(u64, u64)>) =
                units.iter().partition(|&&(a, b)| keyed_meets(lines, a - start, b - start));
            for &(a, b) in &kept {
                self.runs.set(a, b, Some(Kind::Kept(KeptBy::File)));
            }
            COUNTS[KEPT_KEYED].fetch_add(kept.len() as u64, Relaxed);
            self.seeded_keyed += kept.len();
            units = rest;
        }
        if units.is_empty() {
            return;
        }
        // View memory: `crate::watch` guards it by blocks made read-only,
        // which our guard on a page of the block undoes or makes fail.
        if !own_views() && self.is_view(id, units[0].0) {
            refuse(&mut self.runs, &units[..], REFUSED_VIEW);
            return;
        }
        // The guards go on whole stretches of units, each its own range of
        // the guard's (the copy's pages claimed as one first: no room taken
        // per stretch).
        if !crate::landreads::claim(lo as usize, hi as usize) {
            refuse(&mut self.runs, &units[..], REFUSED_GUARD);
            return;
        }
        let mut i = 0;
        while i < units.len() {
            let mut j = i + 1;
            while j < units.len() && units[j].0 == units[j - 1].1 {
                j += 1;
            }
            let (a, b) = (units[i].0, units[j - 1].1);
            if crate::landreads::guard_range_all(a as usize, b as usize) {
                self.runs.set(a, b, Some(Kind::Owned { copy: Arc::downgrade(copy), id }));
                self.moved = true;
                ever_add(a, b, id);
                ANY.store(true, Relaxed);
                COUNTS[OWNED_NEW].fetch_add((j - i) as u64, Relaxed);
                let (pa, pb) = (a.max(from), b.min(to));
                if pa < pb {
                    mine.push((pa, pb));
                }
            } else {
                refuse(&mut self.runs, &units[i..j], REFUSED_GUARD);
            }
            i = j;
        }
    }

    /// [`State::decide`] for [`class_rule`]: of the undecided stretch
    /// `[from, to)`, the whole pages of card-owned buffers
    /// (`crate::cardclass::card_owned_pages`) are owned, each its own range
    /// of the guard's, where every page can be guarded and no other copy
    /// lies over it (else refused for a while, as units are); the rest is
    /// kept ([`KeptBy::Class`]) until a buffer is made there.
    #[allow(clippy::too_many_arguments)]
    fn decide_by_class(&mut self, copy: &Arc<Shadow>, id: u64, lo: u64, hi: u64, from: u64, to: u64, frame: u64, mine: &mut Vec<(u64, u64)>) {
        if from >= to {
            return;
        }
        self.moved = true;
        let parts = crate::cardclass::card_owned_pages(from, to);
        let mut here = from;
        for &(a, b) in &parts {
            if a > here {
                self.runs.set(here, a, Some(Kind::Kept(KeptBy::Class)));
            }
            here = b;
        }
        if here < to {
            self.runs.set(here, to, Some(Kind::Kept(KeptBy::Class)));
        }
        if parts.is_empty() {
            return;
        }
        let refuse = |runs: &mut Runs, parts: &[(u64, u64)], count: usize| {
            for &(a, b) in parts {
                runs.set(a, b, Some(Kind::Refused { until: frame + RECHECK_FRAMES }));
            }
            COUNTS[count].fetch_add(parts.len() as u64, Relaxed);
        };
        if !own_views() && self.is_view(id, parts[0].0) {
            refuse(&mut self.runs, &parts[..], REFUSED_VIEW);
            return;
        }
        // `VICTORY_CARD_CLASS=bare` (unsafe, for measurement only): owned
        // with no guard.
        if unprotected() {
            for &(a, b) in &parts {
                if crate::shadow::others_over(copy, a, b) {
                    refuse(&mut self.runs, &[(a, b)], REFUSED_OTHERS);
                } else {
                    self.runs.set(a, b, Some(Kind::Owned { copy: Arc::downgrade(copy), id }));
                    ever_add(a, b, id);
                    ANY.store(true, Relaxed);
                    COUNTS[OWNED_NEW].fetch_add(1, Relaxed);
                    mine.push((a, b));
                }
            }
            return;
        }
        if !crate::landreads::claim(lo as usize, hi as usize) {
            refuse(&mut self.runs, &parts[..], REFUSED_GUARD);
            return;
        }
        for &(a, b) in &parts {
            if crate::shadow::others_over(copy, a, b) {
                refuse(&mut self.runs, &[(a, b)], REFUSED_OTHERS);
            } else if crate::landreads::guard_range_all(a as usize, b as usize) {
                self.runs.set(a, b, Some(Kind::Owned { copy: Arc::downgrade(copy), id }));
                ever_add(a, b, id);
                ANY.store(true, Relaxed);
                COUNTS[OWNED_NEW].fetch_add(1, Relaxed);
                mine.push((a, b));
            } else {
                refuse(&mut self.runs, &[(a, b)], REFUSED_GUARD);
            }
        }
    }
}

/// [`class_rule`]: the title made a buffer over `[from, to)`
/// (`crate::cardclass`, after its records changed). Card-owned: what of its
/// whole pages was kept, for the class or for a read of an earlier buffer
/// there, is undecided again (the next declaration decides it). Else: what of
/// its pages is owned goes back (fetched whole with the next submission, as
/// when another copy comes over it) and is kept; the counts of
/// `crate::cardclass` say how many. (After larp's `wcheap.rs`, whose records
/// also follow the creations.)
pub(crate) fn class_made(from: u64, to: u64, card: bool) -> u64 {
    if !class_rule() || !enabled() || from >= to {
        return 0;
    }
    let (a, b) = if card { (from.next_multiple_of(PAGE), to & !(PAGE - 1)) } else { (from & !(PAGE - 1), to.next_multiple_of(PAGE)) };
    if a >= b {
        return 0;
    }
    // (Nothing decided there, most of the time: no lock.)
    {
        let now = DECIDED_NOW.read().unwrap_or_else(|e| e.into_inner());
        let i = now.partition_point(|r| r.1 <= a);
        if now.get(i).is_none_or(|r| r.0 >= b) {
            return 0;
        }
    }
    let frame = crate::frame::current();
    let mut unguard: Vec<(u64, u64)> = Vec::new();
    let mut changed = 0;
    {
        let mut state = lock();
        let Some(st) = state.as_mut() else {
            return 0;
        };
        for (x, y, kind) in st.runs.meeting(a, b) {
            let (x, y) = (x.max(a), y.min(b));
            match (card, &kind) {
                (true, Kind::Kept(KeptBy::Class | KeptBy::Read)) => st.runs.set(x, y, None),
                (false, Kind::Owned { copy, .. }) => {
                    st.give_back(copy, x, y, false, frame, plain_back());
                    st.runs.set(x, y, Some(Kind::Kept(KeptBy::Class)));
                    unguard.push((x, y));
                }
                _ => continue,
            }
            st.moved = true;
            changed += 1;
        }
        published(st);
    }
    for (x, y) in unguard {
        crate::landreads::unguard_part(x as usize, y as usize);
    }
    changed
}

/// [`class_rule`]: the owned stretches now, bytes and how many (no lock of
/// the state's).
pub(crate) fn owned_now() -> (u64, usize) {
    let now = OWNED_NOW.read().unwrap_or_else(|e| e.into_inner());
    (now.iter().map(|r| r.1 - r.0).sum(), now.len())
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether anything is owned (or was, since the rule was last off): the
/// fault handler and the steps look no further without it.
static ANY: AtomicBool = AtomicBool::new(false);

/// Told when a read waits for a fetch, for the thread that fetches.
static WANTED: Condvar = Condvar::new();
/// Told when units were given back, for the reads that wait.
static DONE: Condvar = Condvar::new();

/// What the rule ever left on the card, per copy (first address, end, copy
/// number), for the refreshes ([`kept_parts`]). Only added to (and joined);
/// a copy's go when it is found gone.
static EVER: RwLock<Vec<(u64, u64, u64)>> = RwLock::new(Vec::new());

/// The owned stretches now (first address, end, copy number), in order,
/// made again when they change ([`publish`], under the state's lock): for
/// the steps' look ([`may_own`]) without the state's lock.
static OWNED_NOW: RwLock<Vec<(u64, u64, u64)>> = RwLock::new(Vec::new());

/// All stretches decided now (first address, end, what), in order, made
/// again with [`OWNED_NOW`]: for declarations over memory all decided
/// ([`decided_whole`]) without the state's lock.
static DECIDED_NOW: RwLock<Vec<(u64, u64, Decided)>> = RwLock::new(Vec::new());

/// What is decided of a stretch, as published ([`DECIDED_NOW`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decided {
    /// Owned by the copy of this number.
    Owned(u64),
    /// Kept (whatever the reason).
    Kept,
    /// Refused until this frame.
    Refused(u64),
}

/// `[from, to)` of copy `id` is owned: its refreshes take that memory by
/// the dwords the title changed from here on.
fn ever_add(from: u64, to: u64, id: u64) {
    let mut ever = EVER.write().unwrap_or_else(|e| e.into_inner());
    EVER_ANY.store(true, Relaxed);
    // ([`class_rule`] owns buffers' whole pages, apart by a page or more:
    // stretches of a copy that near are one, the memory between taken by the
    // dwords too, so that the refreshes look through fewer.)
    let near = if class_rule() { BLOCK } else { 0 };
    if let Some(e) = ever.iter_mut().find(|e| e.2 == id && e.0 <= to + near && from <= e.1 + near) {
        e.0 = e.0.min(from);
        e.1 = e.1.max(to);
        return;
    }
    ever.push((from, to, id));
}

/// Copy `id` is gone.
fn ever_forget(id: u64) {
    EVER.write().unwrap_or_else(|e| e.into_inner()).retain(|e| e.2 != id);
}

/// `[from, to)` of copy `id` left the rule and its fetch is in: its
/// refreshes take it as any copy's memory from here on.
fn ever_remove(from: u64, to: u64, id: u64) {
    let mut ever = EVER.write().unwrap_or_else(|e| e.into_inner());
    let mut rest: Vec<(u64, u64, u64)> = Vec::new();
    ever.retain(|e| {
        if e.2 != id || e.1 <= from || to <= e.0 {
            return true;
        }
        if e.0 < from {
            rest.push((e.0, from, id));
        }
        if to < e.1 {
            rest.push((to, e.1, id));
        }
        false
    });
    ever.extend(rest);
}

/// `crate::shadow`'s refresh of title memory `[from, to)` of copy `id`: the
/// parts of it the rule ever left on the card (in order, apart), which take
/// only the dwords the title changed. What was given back stays so: its
/// CPU side may be older than the card's until the fetch is in, and a page
/// sent up whole would go over the card's bytes (units that left the rule
/// for [`leave_rule`] go once their fetch is in, [`ever_remove`]). Empty for anything else
/// (no lock taken unless the rule ever owned something).
pub(crate) fn kept_parts(id: u64, from: usize, to: usize) -> Vec<(usize, usize)> {
    if !EVER_ANY.load(Relaxed) || from >= to {
        return Vec::new();
    }
    let (from, to) = (from as u64, to as u64);
    let mut parts: Vec<(usize, usize)> = {
        let ever = EVER.read().unwrap_or_else(|e| e.into_inner());
        ever.iter().filter(|e| e.2 == id && e.0 < to && from < e.1).map(|e| (e.0.max(from) as usize, e.1.min(to) as usize)).collect()
    };
    if parts.len() > 1 {
        parts.sort_unstable();
        let mut joined: Vec<(usize, usize)> = Vec::with_capacity(parts.len());
        for (a, b) in parts {
            match joined.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => joined.push((a, b)),
            }
        }
        parts = joined;
    }
    parts
}

/// Whether [`EVER`] was ever added to.
static EVER_ANY: AtomicBool = AtomicBool::new(false);

/// The state's stretches as published ([`DECIDED_NOW`]): in order, those
/// that touch and are alike joined (owned by one copy, kept; refusals each
/// with its own frame).
fn decided_list(runs: &Runs) -> Vec<(u64, u64, Decided)> {
    let mut out: Vec<(u64, u64, Decided)> = Vec::with_capacity(runs.0.len());
    for (&from, run) in &runs.0 {
        let what = match run.kind {
            Kind::Owned { id, .. } => Decided::Owned(id),
            Kind::Kept(_) => Decided::Kept,
            Kind::Refused { until } => Decided::Refused(until),
        };
        if let Some(last) = out.last_mut()
            && last.1 == from
        {
            match (last.2, what) {
                (Decided::Owned(x), Decided::Owned(y)) if x == y => {
                    last.1 = run.to;
                    continue;
                }
                (Decided::Kept, Decided::Kept) => {
                    last.1 = run.to;
                    continue;
                }
                _ => {}
            }
        }
        out.push((from, run.to, what));
    }
    out
}

/// [`OWNED_NOW`] and [`DECIDED_NOW`] made again from the state's stretches.
fn publish(runs: &Runs) {
    let now: Vec<(u64, u64, u64)> =
        runs.0.iter().filter_map(|(&from, run)| owned_id(&run.kind).map(|id| (from, run.to, id))).collect();
    *OWNED_NOW.write().unwrap_or_else(|e| e.into_inner()) = now;
    *DECIDED_NOW.write().unwrap_or_else(|e| e.into_inner()) = decided_list(runs);
}

/// If all of `[from, to)` (`from < to`) is decided by `now` ([`DECIDED_NOW`])
/// so that a declaration of copy `id` there needs nothing decided or undone
/// at frame `frame` (owned by that copy, kept, or refused until a later
/// frame): what of it the copy owns (cut to it, in order) and the bytes of
/// it kept. Else `None`: [`sort_out`] under the state's lock. For such a
/// range both give the same.
fn settled(now: &[(u64, u64, Decided)], id: u64, from: u64, to: u64, frame: u64) -> Option<(Vec<(u64, u64)>, u64)> {
    let mut i = now.partition_point(|r| r.1 <= from);
    let mut here = from;
    let mut mine: Vec<(u64, u64)> = Vec::new();
    let mut kept = 0;
    while here < to {
        let &(a, b, what) = now.get(i)?;
        if a > here {
            return None;
        }
        let end = b.min(to);
        match what {
            Decided::Owned(owner) if owner == id => mine.push((here, end)),
            Decided::Kept => kept += end - here,
            Decided::Refused(until) if frame < until => {}
            _ => return None,
        }
        here = b;
        i += 1;
    }
    Some((mine, kept))
}

/// [`settled`] by the stretches published now, without the state's lock: a
/// declaration over memory all decided, most of them every frame, needs
/// nothing of the state. (What is published changes under the state's lock
/// all at once: this sees the stretches as they were before or after a
/// change, as [`cut_declared`] would have, a moment earlier or later.)
fn decided_whole(id: u64, from: u64, to: u64, frame: u64) -> Option<(Vec<(u64, u64)>, u64)> {
    if from >= to || !lock_free() {
        return None;
    }
    let now = DECIDED_NOW.read().unwrap_or_else(|e| e.into_inner());
    if now.is_empty() {
        return None;
    }
    settled(&now, id, from, to, frame)
}

/// Whether declarations over memory all decided go by [`DECIDED_NOW`]
/// without the state's lock (round 12; `VICTORY_CARD_OWNS_ALL_LOCK_FREE=0`:
/// every one under the lock, as in round 11, for an A/B of the round 12
/// hangs at load-in).
fn lock_free() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_OWNS_ALL_LOCK_FREE").is_none_or(|v| v != "0"))
}

/// Of a declaration of copy `id` over `[a, b)` at frame `frame`, by the
/// state's stretches ([`cut_declared`], under the state's lock).
#[derive(Default)]
struct Sorted {
    /// What the copy owns, in order.
    mine: Vec<(u64, u64)>,
    /// Bytes kept.
    kept: u64,
    /// What nothing is decided of (with what is decided no longer, below).
    gaps: Vec<(u64, u64)>,
    /// Stretches decided no longer: refusals run out, copies gone; and how
    /// many of them were refusals.
    stale: Vec<(u64, u64)>,
    again: u64,
    /// Stretches another copy owns.
    others: Vec<(u64, u64, Weak<Shadow>)>,
}

/// [`Sorted`] of `[a, b)` (`a < b`) by `runs`. With no gaps, stale or
/// others, [`settled`] of the same stretches published says the same.
fn sort_out(runs: &Runs, id: u64, a: u64, b: u64, frame: u64) -> Sorted {
    let mut s = Sorted::default();
    let mut here = a;
    for (from, to, kind) in runs.meeting_iter(a, b) {
        if from > here {
            s.gaps.push((here, from));
        }
        let (pa, pb) = (from.max(here), to.min(b));
        match kind {
            Kind::Owned { id: owner, .. } if *owner == id => s.mine.push((pa, pb)),
            Kind::Owned { copy: other, .. } if other.strong_count() == 0 => {
                s.stale.push((from, to));
                s.gaps.push((pa, pb));
            }
            Kind::Owned { copy: other, .. } => s.others.push((from, to, other.clone())),
            Kind::Refused { until } if frame >= *until => {
                s.again += 1;
                s.stale.push((from, to));
                s.gaps.push((pa, pb));
            }
            Kind::Refused { .. } => {}
            Kind::Kept(_) => s.kept += pb - pa,
        }
        here = pb;
    }
    if here < b {
        s.gaps.push((here, b));
    }
    s
}

/// After a change of the state: [`OWNED_NOW`] and [`DECIDED_NOW`] made
/// again if stretches changed.
fn published(st: &mut State) {
    if std::mem::take(&mut st.moved) {
        publish(&st.runs);
    }
}

/// Whether title memory `[at, at + len)` may meet an owned stretch (the
/// steps' look before [`steps_meet`]; no lock of the state's).
pub(crate) fn may_own(at: usize, len: usize) -> bool {
    if !ANY.load(Relaxed) || len == 0 {
        return false;
    }
    let (at, end) = (at as u64, at.saturating_add(len) as u64);
    let now = OWNED_NOW.read().unwrap_or_else(|e| e.into_inner());
    let i = now.partition_point(|r| r.1 <= at);
    now.get(i).is_some_and(|r| r.0 < end)
}

/// The step look of a submission (`Host::card_all_reads`) that began at
/// `began` is done (its fetch, if any, not counted).
pub(crate) fn steps_spent(began: Instant) {
    COUNTS[STEP_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    COUNTS[STEP_CALLS].fetch_add(1, Relaxed);
}

/// A refresh of copy `id` (at `start`, `len` bytes) took title memory
/// `[from, to)` the rule keeps by the dwords that changed, beginning at
/// `began`: `pages` compared, `same` of them with no byte changed. For the
/// line, and for [`leave_rule`] (taken by the next [`frame`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn refreshed(id: u64, (start, len): (u64, u64), from: usize, to: usize, pages: u64, same: u64, began: Instant) {
    let ns = began.elapsed().as_nanos() as u64;
    let (from, to) = (from as u64, to as u64);
    COUNTS[TAKE_NS].fetch_add(ns, Relaxed);
    COUNTS[TAKE_BYTES].fetch_add(to - from, Relaxed);
    COUNTS[TAKE_PAGES].fetch_add(pages, Relaxed);
    COUNTS[TAKE_SAME].fetch_add(same, Relaxed);
    let mut takes = TAKES.lock().unwrap_or_else(|e| e.into_inner());
    if takes.len() < TAKES_MOST {
        takes.push(Take { id, start, len, from, to, ns, pages, same });
    } else {
        COUNTS[TAKES_LOST].fetch_add(1, Relaxed);
    }
}

/// Who told a piece a refresh took by the dwords that changed written
/// ([`pieces_taken`]): the kernel's asking, a write fault on our read guard
/// (the title's CPU), a landing of ours.
pub(crate) const TOLD_ASKING: usize = 0;
pub(crate) const TOLD_GUARD: usize = 1;
pub(crate) const TOLD_LANDING: usize = 2;

/// Of the refreshes by the dwords that changed since the last line, the 64
/// KiB pieces compared ([`crate::shadow`]'s pieces) and those with no byte
/// changed: by owned now by the copy (`0..3`) or only ever kept (`3..6`),
/// and who told it written (`TOLD_`).
static BY_PIECE: [[AtomicU64; 2]; 6] = [const { [const { AtomicU64::new(0) }; 2] }; 6];

/// `VICTORY_CARD_OWNS_SKIP=count` (off by default; `1` is taken as `count`):
/// the general rule's refreshes by the dwords that changed count the 64
/// KiB pieces a skip could leave unread, those owned now with no fault on
/// our read guard and no landing of ours since the last look, and still
/// read and compare them: of those, the ones that had changed all the same
/// are what a skip would have missed ("false clean"). Counted only: a
/// guard fault is not the only way such a piece changes (the kernel's
/// access past [`KERNEL_WAIT`] takes the guards off with no fault,
/// [`kernel_access`]; a refresh's opening leaves writes of other threads
/// unseen meanwhile, `crate::landreads::open_for_refresh`; a remap of the
/// title's memory drops the protection), so nothing is skipped.
pub(crate) fn skip_count() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_CARD_OWNS_SKIP").ok().as_deref().map(str::trim) {
        Some("count") => true,
        Some("1") => {
            tracing::warn!(
                "VICTORY_CARD_OWNS_SKIP=1: the skip is not made (a guard fault is not the only way an owned piece changes); \
                 counted only, as VICTORY_CARD_OWNS_SKIP=count"
            );
            true
        }
        _ => false,
    })
}

/// [`skip_count`] since the last line: pieces a skip could leave, their
/// bytes, of them changed all the same, their bytes.
static SKIPPABLE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A refresh's [`SKIPPABLE`] counts.
pub(crate) fn skippable(counts: &[u64; 4]) {
    for (into, &n) in SKIPPABLE.iter().zip(counts) {
        if n > 0 {
            into.fetch_add(n, Relaxed);
        }
    }
}

/// A refresh's pieces by owned now or not, and who told ([`BY_PIECE`]).
pub(crate) fn pieces_taken(counts: &[[u64; 2]; 6]) {
    for (into, n) in BY_PIECE.iter().zip(counts) {
        for k in 0..2 {
            if n[k] > 0 {
                into[k].fetch_add(n[k], Relaxed);
            }
        }
    }
}

/// The stretches of `[from, to)` copy `id` owns now (in order; from what is
/// published, [`OWNED_NOW`]).
pub(crate) fn owned_parts(id: u64, from: usize, to: usize) -> Vec<(usize, usize)> {
    if !ANY.load(Relaxed) || from >= to {
        return Vec::new();
    }
    let (from, to) = (from as u64, to as u64);
    let now = OWNED_NOW.read().unwrap_or_else(|e| e.into_inner());
    let i = now.partition_point(|r| r.1 <= from);
    now[i..]
        .iter()
        .take_while(|r| r.0 < to)
        .filter(|r| r.2 == id)
        .map(|r| (r.0.max(from) as usize, r.1.min(to) as usize))
        .collect()
}

/// Since the last line.
static COUNTS: [AtomicU64; 48] = [const { AtomicU64::new(0) }; 48];
/// Declarations with a part left on the card (each list once), and their
/// bytes left on the card.
const DECLS: usize = 0;
const BYTES: usize = 1;
/// Units newly owned; refused for another copy over them, for pages the
/// guard cannot hold; declared bytes on kept units.
const OWNED_NEW: usize = 2;
const REFUSED_OTHERS: usize = 3;
const REFUSED_GUARD: usize = 4;
const KEPT_BYTES: usize = 5;
/// Reads by the title (or a library) of owned units: their fetch came in
/// time, came late (or had no room).
const IN_TIME: usize = 6;
const LATE: usize = 7;
/// Other touches of owned units the guard saw: writes, refreshes and
/// landings of ours, reads by other code of ours.
const WRITES: usize = 8;
const MARKED: usize = 9;
const OURS_READS: usize = 10;
/// Ranges given back: read by the title's CPU, read by a step of ours,
/// another copy came over them, the A/B phase went off; owned ranges of
/// copies gone (forgotten).
const GIVEN_READ: usize = 11;
const GIVEN_STEP: usize = 12;
const GIVEN_OTHERS: usize = 13;
const GIVEN_AB: usize = 14;
const GONE: usize = 15;
/// Fetches for reads: how many, bytes fetched, bytes put into title memory,
/// microseconds waited for the card; fetches that could not be made.
const FETCHES: usize = 16;
const FETCHED: usize = 17;
const PUT: usize = 18;
const WAITED: usize = 19;
const FAILED: usize = 20;
/// The rule's own work: declarations cut ([`cut_declared`]), their
/// nanoseconds; the steps' looks, their nanoseconds; refreshes of kept
/// memory by the dwords that changed, their nanoseconds (threads together)
/// and bytes.
const DECL_CALLS: usize = 21;
const DECL_NS: usize = 22;
const STEP_CALLS: usize = 23;
const STEP_NS: usize = 24;
const TAKE_NS: usize = 25;
const TAKE_BYTES: usize = 26;
/// Refusals that ran out and were looked at again.
const REFUSED_AGAIN: usize = 27;
/// Ranges given back: written by the title's CPU often ([`leave_rule`]).
const GIVEN_WRITTEN: usize = 28;
/// Write faults on owned memory not told by unit (no room).
const WRITES_LOST: usize = 29;
/// Of the refreshes by the dwords that changed: pages compared, pages with
/// no byte changed; refreshes not told by copy (no room).
const TAKE_PAGES: usize = 30;
const TAKE_SAME: usize = 31;
const TAKES_LOST: usize = 32;
/// Units refused for view memory ([`own_views`]); kept by the kept list's
/// lines by a copy's length.
const REFUSED_VIEW: usize = 33;
const KEPT_KEYED: usize = 34;
/// Ranges given back: refreshed by the dwords that changed often
/// ([`leave_rule`]).
const GIVEN_REFRESHED: usize = 35;
/// Declarations cut with no lock ([`decided_whole`]), and their nanoseconds
/// (part of [`DECL_NS`]).
const DECL_FAST: usize = 36;
const DECL_FAST_NS: usize = 38;
/// Units an undecided stretch of a declaration met that were decided in
/// part (by another copy's stretch, a kept range by address): left
/// undecided, looked at again with each declaration there.
const PART_DECIDED: usize = 39;
/// Ranges whose "ever kept" went after their fetch ([`ever_remove`]).
const EVER_DROPPED: usize = 37;
/// Stretches whose "ever kept" went once their give-back was in, not
/// fetched ([`State::plain_now`]).
const EVER_LATE: usize = 40;
/// The leave rule's batch ([`State::leave_batch`]): units that began to
/// leave, the runs they went as, frames with a batch; runs whose whole fetch
/// was in, kept from then on ([`State::leave_landed`]).
const LEFT_UNITS: usize = 41;
const LEFT_RUNS: usize = 42;
const LEFT_FRAMES: usize = 43;
const LEFT_IN: usize = 44;
/// Accesses of the kernel's for the title ([`kernel_access`]) that met owned
/// units: those given back in time, those still owned at the wait's end
/// (their guards taken off all the same), and the units they met.
const KERNEL_IN_TIME: usize = 45;
const KERNEL_LATE: usize = 46;
const KERNEL_UNITS: usize = 47;

/// The `who` of a want that is no read: a unit written by the CPU often,
/// refreshed by the dwords that changed often ([`leave_rule`]; its `site`: the
/// frames of 64 it was refreshed in, times 256, and written in).
const WRITTEN_WANT: u8 = 255;
const REFRESHED_WANT: u8 = 254;

/// A declaration left `bytes` on the card (counted once per list and
/// declared range).
pub(crate) fn left(bytes: u64) {
    COUNTS[DECLS].fetch_add(1, Relaxed);
    COUNTS[BYTES].fetch_add(bytes, Relaxed);
    if class_rule() {
        crate::cardclass::left(bytes);
    }
}

/// Of a declared write `[at, at + len)` to `copy` (a copy in the card's
/// memory), what is still to be declared (address, bytes) and the bytes left
/// on the card; `None` if nothing of it is left on the card (declared as it
/// is). Decides the units it meets that are not decided yet.
pub(crate) fn cut_declared(copy: &Arc<Shadow>, at: u64, len: u64) -> Option<(Vec<(u64, u64)>, u64)> {
    if len == 0 || !on() || !copy.carded() || !copy.kernel_watched() {
        return None;
    }
    let (start, size) = copy.span();
    let (lo, hi) = (start.next_multiple_of(PAGE), (start + size) & !(PAGE - 1));
    let (a, b) = (at.max(lo), at.saturating_add(len).min(hi));
    if a >= b {
        return None;
    }
    let id = copy.id();
    let began = Instant::now();
    let frame = crate::frame::current();
    // All decided (owned by this copy, kept, refused with time left): from
    // what is published, no lock.
    if let Some((mine, kept)) = decided_whole(id, a, b, frame) {
        let out = crate::cardowns::cut(mine.into_iter(), at, len);
        if kept > 0 {
            COUNTS[KEPT_BYTES].fetch_add(kept, Relaxed);
        }
        let ns = began.elapsed().as_nanos() as u64;
        COUNTS[DECL_CALLS].fetch_add(1, Relaxed);
        COUNTS[DECL_FAST].fetch_add(1, Relaxed);
        COUNTS[DECL_NS].fetch_add(ns, Relaxed);
        COUNTS[DECL_FAST_NS].fetch_add(ns, Relaxed);
        return out;
    }
    let mut mine = {
        let mut state = lock();
        let st = state.get_or_insert_with(State::new);
        let Sorted { mut mine, kept, gaps, stale, again, others } = sort_out(&st.runs, id, a, b, frame);
        if kept > 0 {
            COUNTS[KEPT_BYTES].fetch_add(kept, Relaxed);
        }
        if again > 0 {
            COUNTS[REFUSED_AGAIN].fetch_add(again, Relaxed);
        }
        for (from, to) in stale {
            st.runs.set(from, to, None);
            st.moved = true;
            crate::landreads::unguard_part(from as usize, to as usize);
        }
        // Another copy keeps shaders' writes here: it came over this one's
        // memory after it was owned (or this one over its). What it holds
        // comes back, whole, and neither keeps the memory for a while.
        for (from, to, other) in others {
            st.give_back(&other, from, to, false, frame, plain_back());
            st.runs.set(from, to, Some(Kind::Refused { until: frame + RECHECK_FRAMES }));
            st.moved = true;
            crate::landreads::unguard_part(from as usize, to as usize);
            COUNTS[GIVEN_OTHERS].fetch_add(1, Relaxed);
        }
        for (from, to) in gaps {
            st.decide(copy, id, lo, hi, from, to, frame, &mut mine);
        }
        published(st);
        mine
    };
    let out = if mine.is_empty() {
        None
    } else {
        mine.sort_unstable();
        crate::cardowns::cut(mine.into_iter(), at, len)
    };
    COUNTS[DECL_CALLS].fetch_add(1, Relaxed);
    COUNTS[DECL_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    out
}

/// A unit read on the CPU: of an owned stretch of `copy`, title memory
/// `[from, to)`, and what read it (for the kept list).
pub(crate) struct Unit {
    pub(crate) copy: Arc<Shadow>,
    pub(crate) from: usize,
    pub(crate) to: usize,
    what: String,
    /// Why it goes back (one of the `GIVEN_` counts).
    why: usize,
    /// Who read it, and where (a `Who` as a number; the instruction, or 0).
    who: u8,
    site: usize,
}

/// The fault handler (`crate::landreads::fault`), on the faulting thread:
/// `page` of title memory was read by the title's code (or a library's),
/// `site` where, and its guard was ours. If it is owned, the thread that
/// fetches is asked for its unit, and this waits (a while at most) until the
/// unit is given back: the read, made again, sees the card's bytes. No
/// allocation here.
pub(crate) fn read_fault(page: usize, who: Who, tid: u32, site: usize) {
    if !ANY.load(Relaxed) {
        return;
    }
    let page = page as u64;
    let began = std::time::Instant::now();
    let deadline = began + wait();
    let mut state = lock();
    {
        let Some(st) = state.as_mut() else {
            return;
        };
        if st.runs.owned_at(page).is_none() {
            return;
        }
        if st.sites.len() < st.sites.capacity() {
            st.sites.push((page, tid, site, who as u8));
        }
        if !st.wants.iter().any(|w| w.0 / BLOCK == page / BLOCK) {
            if st.wants.len() >= st.wants.capacity() {
                COUNTS[LATE].fetch_add(1, Relaxed);
                if class_rule() {
                    crate::cardclass::read_stall(began.elapsed(), false);
                }
                return;
            }
            st.wants.push((page, site, who as u8));
        }
    }
    WANTED.notify_one();
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            COUNTS[LATE].fetch_add(1, Relaxed);
            if class_rule() {
                crate::cardclass::read_stall(began.elapsed(), false);
            }
            return;
        }
        state = DONE.wait_timeout(state, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        if !state.as_ref().is_some_and(|st| st.runs.owned_at(page).is_some()) {
            COUNTS[IN_TIME].fetch_add(1, Relaxed);
            if class_rule() {
                crate::cardclass::read_stall(began.elapsed(), true);
            }
            return;
        }
    }
}

/// How long [`kernel_access`] waits for the units it met to be given back.
const KERNEL_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The kernel is about to write (a file read, a DirectStorage read to an
/// address, a socket's receive) or read (a file write, a send) title memory
/// `[at, at + len)` for the title (`crate::watch::kernel_writing`,
/// `crate::kernel_reading`). Owned units there are given back as for a read
/// of the title's ([`read_fault`]; on the kept list as the kernel's), and
/// this waits until they are, [`KERNEL_WAIT`] at most: the kernel's access
/// does not fault into our handler. On a page with our guard
/// (`PAGE_GUARD`) it takes the guard off without a fault and fails itself
/// (a read cut short, taken by the title for what the file holds), and on
/// an owned page it would write bytes the card's copy then goes over, or
/// read bytes older than the card's. Units still owned at the wait's end
/// have their guards taken off all the same, so the access does not fail
/// (counted; the guards come back with the next refresh's opening).
pub(crate) fn kernel_access(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    // (Looked at first without the state's lock: most accesses meet nothing
    // owned.)
    if may_own(at, len) {
        give_back_for_kernel(at, len);
    }
    // (Given back, their guards come off after the waiters are told: off now
    // here, so the access does not find one; and other guards of ours there,
    // `crate::landreads`' samples, as well.)
    crate::landreads::kernel_open(at, len);
}

/// [`kernel_access`]'s giving back of the owned units in `[at, at + len)`,
/// and its wait.
fn give_back_for_kernel(at: usize, len: usize) {
    let (from, to) = (at as u64, at.saturating_add(len) as u64);
    // An address of each owned block met.
    let owned_in = |st: &State| -> Vec<u64> {
        let mut pages: Vec<u64> = Vec::new();
        for (a, b, kind) in st.runs.meeting_iter(from, to) {
            if owned_id(kind).is_none() {
                continue;
            }
            let (a, b) = (a.max(from), b.min(to));
            let mut block = a & !(BLOCK - 1);
            while block < b {
                let page = block.max(a);
                if pages.last().is_none_or(|&p| p / BLOCK != page / BLOCK) {
                    pages.push(page);
                }
                block += BLOCK;
            }
        }
        pages
    };
    let deadline = std::time::Instant::now() + KERNEL_WAIT;
    let mut state = lock();
    {
        let Some(st) = state.as_mut() else {
            return;
        };
        let pages = owned_in(st);
        if pages.is_empty() {
            return;
        }
        COUNTS[KERNEL_UNITS].fetch_add(pages.len() as u64, Relaxed);
        for page in pages {
            if !st.wants.iter().any(|w| w.0 / BLOCK == page / BLOCK) && st.wants.len() < st.wants.capacity() {
                st.wants.push((page, 0, Who::Kernel as u8));
            }
        }
    }
    WANTED.notify_one();
    let in_time = loop {
        if state.as_ref().is_none_or(|st| owned_in(st).is_empty()) {
            break true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            break false;
        }
        state = DONE.wait_timeout(state, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
    };
    drop(state);
    COUNTS[if in_time { KERNEL_IN_TIME } else { KERNEL_LATE }].fetch_add(1, Relaxed);
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !in_time && !SAID.swap(true, Relaxed) {
        tracing::warn!(
            "an access of the kernel's for the title met memory the card owns and its units were not given back in {} ms: its \
             guards are taken off so that the access does not fail (VICTORY_CARD_OWNS_ALL; counted in its line from now on)",
            KERNEL_WAIT.as_millis()
        );
    }
}

/// The thread that fetches for the title's reads ([`read_fault`]): the
/// units asked for come from the card (the submission lock taken), and go
/// back.
fn fetcher() {
    crate::cores::keep_on_fast_cores("victory-card-reads");
    loop {
        let mut state = lock();
        let wanted: Vec<(u64, usize, u8)> = loop {
            if state.as_ref().is_some_and(|st| !st.wants.is_empty()) {
                break state.as_mut().map(|st| st.wants.drain(..).collect()).unwrap_or_default();
            }
            state = WANTED.wait(state).unwrap_or_else(|e| e.into_inner());
        };
        let mut units: Vec<Unit> = Vec::new();
        if let Some(st) = state.as_ref() {
            for &(page, site, who) in &wanted {
                let Some((from, run)) = st.runs.owned_at(page) else {
                    continue;
                };
                let Kind::Owned { copy, .. } = &run.kind else {
                    continue;
                };
                let Some(copy) = copy.upgrade() else {
                    continue;
                };
                let block = page & !(BLOCK - 1);
                let (mut a, mut b) = (block.max(from), (block + BLOCK).min(run.to));
                // [`class_rule`]: the whole buffer read (what of it is owned
                // in this stretch), not its 64 KiB unit.
                if class_rule()
                    && let Some((start, end)) = crate::cardclass::buffer_at(page)
                {
                    let (x, y) = (start.next_multiple_of(PAGE).max(from), (end & !(PAGE - 1)).min(run.to));
                    if x <= page && page < y {
                        (a, b) = (x, y);
                    }
                }
                if units.iter().any(|u| u.from == a as usize) {
                    continue;
                }
                let (what, why) = match who {
                    REFRESHED_WANT => (
                        format!(
                            "refreshed by the dwords that changed in {} of 64 frames (written by the CPU in {})",
                            site >> 8,
                            site & 0xff
                        ),
                        GIVEN_REFRESHED,
                    ),
                    WRITTEN_WANT => (
                        format!(
                            "written by the CPU in {} of 64 frames (refreshed by the dwords that changed in {})",
                            site & 0xff,
                            site >> 8
                        ),
                        GIVEN_WRITTEN,
                    ),
                    _ => (read_by(who, site), GIVEN_READ),
                };
                units.push(Unit { copy, from: a as usize, to: b as usize, what, why, who, site });
            }
        }
        drop(state);
        if units.is_empty() {
            DONE.notify_all();
            continue;
        }
        let ranges: Vec<(Arc<Shadow>, usize, usize)> = units.iter().map(|u| (u.copy.clone(), u.from, u.to)).collect();
        let fetched = crate::host::host().and_then(|host| host.card_fetch_locked(&ranges));
        given(&units, fetched);
    }
}

/// What read a unit (who, where), for the kept list.
fn read_by(who: u8, site: usize) -> String {
    let who = Who::from_u8(who).map_or("?", Who::name);
    format!("read by {who} at {}", crate::landreads::place(site))
}

/// `units` were read on the CPU (or written often; each its `why`) and,
/// with `fetched` (bytes, bytes put, microseconds), what the card held of
/// them is in title memory: they go back to the old path for the rest of
/// the run, and those read onto the kept list's file (those that left for
/// being refreshed or written often not). Without `fetched` the first submission
/// fetches them whole. The reads that wait are told.
fn given(units: &[Unit], fetched: Option<(u64, u64, u64)>) {
    let frame = crate::frame::current();
    let mut unguard: Vec<(u64, u64)> = Vec::new();
    // Units that left the rule (and with [`plain_back`] any) and are
    // fetched: refreshed as any copy's memory from here on (title memory
    // holds the card's bytes now). Not fetched, with [`plain_back`]: once the
    // whole fetch of the next submission is in ([`State::plain_now`]).
    let mut plain: Vec<(u64, u64, u64)> = Vec::new();
    {
        let mut state = lock();
        if let Some(st) = state.as_mut() {
            for u in units {
                let (from, to, id) = (u.from as u64, u.to as u64, u.copy.id());
                let (start, size) = u.copy.span();
                // What of it this copy still owns (an A/B phase may have
                // given it back meanwhile, a read of another thread too).
                let parts: Vec<(u64, u64)> = st
                    .runs
                    .meeting(from, to)
                    .into_iter()
                    .filter(|(_, _, kind)| owned_id(kind) == Some(id))
                    .map(|(a, b, _)| (a.max(from), b.min(to)))
                    .collect();
                // Units that left for being refreshed or written often are
                // kept for this run only: on the file, every copy of this
                // length would keep them in every later run.
                let by_rule = matches!(u.why, GIVEN_REFRESHED | GIVEN_WRITTEN);
                for (a, b) in parts {
                    st.runs.set(a, b, Some(Kind::Kept(if by_rule { KeptBy::Left } else { KeptBy::Read })));
                    st.moved = true;
                    st.give_back(&Arc::downgrade(&u.copy), a, b, fetched.is_some(), frame, plain_back());
                    if !by_rule {
                        st.to_save.push(kept_line(start, size, a, b, &u.what));
                    }
                    unguard.push((a, b));
                    if fetched.is_some() && (by_rule || plain_back()) {
                        plain.push((a, b, id));
                    }
                    COUNTS[u.why].fetch_add(1, Relaxed);
                }
            }
            published(st);
        }
    }
    DONE.notify_all();
    if class_rule() {
        for u in units.iter().filter(|u| matches!(u.why, GIVEN_READ | GIVEN_STEP)) {
            crate::cardclass::read_given(u.from as u64, u.to as u64, u.who, u.site, fetched.map(|f| f.1));
        }
    }
    match fetched {
        Some((bytes, put, us)) => {
            COUNTS[FETCHES].fetch_add(1, Relaxed);
            COUNTS[FETCHED].fetch_add(bytes, Relaxed);
            COUNTS[PUT].fetch_add(put, Relaxed);
            COUNTS[WAITED].fetch_add(us, Relaxed);
        }
        None => {
            COUNTS[FAILED].fetch_add(1, Relaxed);
        }
    }
    for (a, b) in unguard {
        crate::landreads::unguard_part(a as usize, b as usize);
    }
    for (a, b, id) in plain {
        ever_remove(a, b, id);
        COUNTS[EVER_DROPPED].fetch_add(1, Relaxed);
    }
}

/// Of a submission's steps done on the CPU (what, address, bytes read; the
/// caller holds the submission lock): the owned units they read.
pub(crate) fn steps_meet(reads: &[(&'static str, usize, usize)]) -> Vec<Unit> {
    if !ANY.load(Relaxed) || reads.is_empty() {
        return Vec::new();
    }
    let state = lock();
    let Some(st) = state.as_ref() else {
        return Vec::new();
    };
    let mut units: Vec<Unit> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &(what, at, len) in reads {
        let (at, end) = (at as u64, at.saturating_add(len) as u64);
        if at >= end {
            continue;
        }
        for (from, to, kind) in st.runs.meeting(at, end) {
            let Kind::Owned { copy, .. } = kind else {
                continue;
            };
            let Some(copy) = copy.upgrade() else {
                continue;
            };
            let (a, b) = (at.max(from), end.min(to));
            let mut block = a & !(BLOCK - 1);
            while block < b {
                let (mut ua, mut ub) = (block.max(from), (block + BLOCK).min(to));
                // [`class_rule`]: the whole buffer read (what of it is owned
                // in this stretch), as for a read of the title's.
                if class_rule()
                    && let Some((start, end)) = crate::cardclass::buffer_at(ua)
                {
                    let (x, y) = (start.next_multiple_of(PAGE).max(from), (end & !(PAGE - 1)).min(to));
                    if x <= ua && ua < y {
                        (ua, ub) = (x, y);
                    }
                }
                if seen.insert(ua) {
                    units.push(Unit {
                        copy: copy.clone(),
                        from: ua as usize,
                        to: ub as usize,
                        what: format!("read by a step of ours on the CPU ({what})"),
                        why: GIVEN_STEP,
                        who: Who::Ours as u8,
                        site: 0,
                    });
                }
                block += BLOCK;
            }
        }
    }
    units
}

/// [`steps_meet`]'s units, fetched (`Host::card_all_reads`): given back.
pub(crate) fn steps_fetched(units: &[Unit], fetched: Option<(u64, u64, u64)>) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Relaxed) < 16
        && let Some(u) = units.first()
    {
        tracing::info!(
            "a step of ours on the CPU reads memory whose shader writes the card keeps (VICTORY_CARD_OWNS_ALL): {} units, the \
             first {:#x}+{:#x} {}; fetched from the card first{}, and the old path's from here on",
            units.len(),
            u.from,
            u.to - u.from,
            u.what,
            if fetched.is_some() { "" } else { " (could not be: whole with this submission)" },
        );
    }
    given(units, fetched);
}

/// Of a submission, after its refreshes: ranges given back (copy, title
/// address, bytes), each with whether it is fetched whole (the first
/// submission after the give-back, unless it was fetched then) or declared
/// as any written range.
pub(crate) fn give_back() -> Vec<(Arc<Shadow>, usize, usize, bool)> {
    if !enabled() {
        return Vec::new();
    }
    let mut state = lock();
    let Some(st) = state.as_mut() else {
        return Vec::new();
    };
    if st.back.is_empty() {
        return Vec::new();
    }
    let frame = crate::frame::current();
    // (Called while the submission is prepared, under its lock: its number
    // is the newest begun.)
    let this = crate::host::submissions().0;
    let mut out = Vec::new();
    st.back.retain_mut(|b| {
        let Some(copy) = b.copy.upgrade() else {
            return false;
        };
        // (Leaving by the batch: declared until the whole fetch is in, and a
        // while after, [`State::leave_landed`].)
        if b.whole_asked && frame > b.until && b.leaving.is_none() {
            return false;
        }
        if copy.carded() {
            out.push((copy, b.from as usize, (b.to - b.from) as usize, !b.whole_asked));
        }
        if !b.whole_asked {
            b.asked_in = this;
        }
        b.whole_asked = true;
        true
    });
    out
}

/// Once a frame (the title's present): what the guard saw of owned units
/// (`events`, `crate::landreads::frame`), the A/B switch's change, the
/// owned units looked through now and then, the kept list's new lines
/// written.
pub(crate) fn frame(events: &[Event]) {
    if !enabled() {
        return;
    }
    let now = on();
    // (0: not known yet, 1: off, 2: on.)
    static WAS: AtomicU8 = AtomicU8::new(0);
    let was = WAS.swap(1 + u8::from(now), Relaxed);
    let frame = crate::frame::current();
    let mut unguard: Vec<(u64, u64)> = Vec::new();
    let save: Vec<String>;
    let mut wanted = false;
    // The refreshes of the rule's memory by the dwords that changed since
    // the last frame ([`refreshed`]).
    let takes: Vec<Take> = std::mem::take(&mut *TAKES.lock().unwrap_or_else(|e| e.into_inner()));
    {
        let mut state = lock();
        let st = state.get_or_insert_with(State::new);
        // (Reads by the title are counted where they wait.)
        let seen: Vec<(&Event, u64)> = events
            .iter()
            .filter_map(|e| st.runs.owned_at(e.page as u64).and_then(|(_, run)| owned_id(&run.kind)).map(|id| (e, id)))
            .collect();
        for (e, id) in seen {
            match (e.who, e.write) {
                (Who::Refresh | Who::Landing, _) => COUNTS[MARKED].fetch_add(1, Relaxed),
                (_, true) => {
                    // By unit: which the title's CPU writes, how often.
                    let block = e.page as u64 & !(BLOCK - 1);
                    if st.seen.len() < SEEN_MOST || st.seen.contains_key(&block) {
                        let s = st.seen.entry(block).or_default();
                        if s.written.mask == 0 || s.written.last != frame {
                            s.frames += 1;
                        }
                        s.written.add(frame);
                        s.faults += 1;
                    } else {
                        COUNTS[WRITES_LOST].fetch_add(1, Relaxed);
                    }
                    st.taken.entry(id).or_default().faults += 1;
                    COUNTS[WRITES].fetch_add(1, Relaxed)
                }
                (Who::Ours, false) => {
                    if st.sites.len() < st.sites.capacity() {
                        st.sites.push((e.page as u64, e.tid, e.rip, Who::Ours as u8));
                    }
                    // [`class_rule`]: a read by code of ours (not a step:
                    // those are fetched for first) got the older bytes and
                    // would fault again at every read after the guard is set
                    // again; its buffer is given back now, fetched whole by
                    // the thread that fetches, without a wait.
                    if class_rule() && !st.wants.iter().any(|w| w.0 / BLOCK == e.page as u64 / BLOCK) && st.wants.len() < st.wants.capacity()
                    {
                        st.wants.push((e.page as u64, e.rip, Who::Ours as u8));
                        wanted = true;
                    }
                    COUNTS[OURS_READS].fetch_add(1, Relaxed)
                }
                (_, false) => 0,
            };
        }
        // By copy for the line; by unit, which our refreshes take, how often
        // (what of it is owned now: what went back is no longer counted).
        for t in &takes {
            let c = st.taken.entry(t.id).or_default();
            (c.start, c.len) = (t.start, t.len);
            c.bytes += t.to - t.from;
            c.ns += t.ns;
            c.pages += t.pages;
            c.same += t.same;
            c.parts += 1;
            let mut block = t.from & !(BLOCK - 1);
            while block < t.to {
                if st.runs.owned_at(block.max(t.from)).is_some() && (st.seen.len() < SEEN_MOST || st.seen.contains_key(&block)) {
                    st.seen.entry(block).or_default().refreshed.add(frame);
                }
                block += BLOCK;
            }
        }
        // The batches of frames before whose whole fetch is in: kept from
        // now on, their guards off ([`State::leave_landed`]).
        let landed = st.leave_landed(frame, crate::host::submissions().1, &mut unguard);
        COUNTS[LEFT_IN].fetch_add(landed, Relaxed);
        // The leave rule ([`leave_rule`]): units written by the title's CPU
        // (round 12: or refreshed by the dwords that changed) in `n` of the
        // last 64 frames leave the rule. (Only a unit touched in this frame
        // can have come to `n`.)
        let rule = leave_rule();
        if rule.n() > 0 && now {
            let mut leaving: Vec<(u64, u32, u32)> = st
                .seen
                .iter()
                .filter(|(_, s)| match rule {
                    Leave::Touched(_) => s.refreshed.last == frame || s.written.last == frame,
                    Leave::Written(_) => s.written.last == frame,
                })
                .filter_map(|(&block, s)| leaves(rule, &s.refreshed, &s.written, frame).map(|(r, w)| (block, r, w)))
                .collect();
            leaving.sort_unstable();
            // By the batch ([`State::leave_batch`]): waiting in turn, owned
            // until then, and until their whole fetch is in.
            if !leave_by_fetcher() {
                for (block, r, w) in leaving.drain(..) {
                    st.seen.remove(&block);
                    st.leaving.insert(block, (r, w));
                }
            }
            if !st.leaving.is_empty() {
                let (units, runs) = st.leave_batch(frame);
                COUNTS[LEFT_UNITS].fetch_add(units, Relaxed);
                COUNTS[LEFT_RUNS].fetch_add(runs, Relaxed);
                COUNTS[LEFT_FRAMES].fetch_add(u64::from(units > 0), Relaxed);
            }
            // Round 12's (`VICTORY_CARD_OWNS_ALL_LEAVE_BY=fetcher`): fetched
            // first by the thread that fetches for reads (their guard stays
            // on until then). (Half the wants' room at most: the rest is the
            // reads'.)
            for (block, r, w) in leaving {
                if st.wants.len() >= WANTS / 2 {
                    break;
                }
                st.seen.remove(&block);
                let Some((from, run)) = st.runs.owned_at(block).or_else(|| st.runs.owned_at(block + BLOCK - PAGE)) else {
                    continue;
                };
                let page = block.max(from).min(run.to - PAGE);
                if !st.wants.iter().any(|want| want.0 / BLOCK == page / BLOCK) {
                    let who = if r >= w { REFRESHED_WANT } else { WRITTEN_WANT };
                    st.wants.push((page, (r as usize) << 8 | w as usize, who));
                    wanted = true;
                }
            }
        }
        if was == 2 && !now {
            tracing::info!("VICTORY_CARD_OWNS_ALL off for this phase: what the card keeps is given back");
            for (from, to, copy) in st.runs.owned() {
                st.give_back(&copy, from, to, false, frame, plain_back());
                unguard.push((from, to));
                COUNTS[GIVEN_AB].fetch_add(1, Relaxed);
            }
            st.leaving.clear();
            // (Leaving by the batch: given back with the rest just now.)
            for b in &mut st.back {
                b.leaving = None;
            }
            st.runs.0.retain(|_, run| matches!(run.kind, Kind::Kept(_)));
            st.moved = true;
            ANY.store(false, Relaxed);
        }
        // Now and then: owned units of copies gone are forgotten, those
        // another copy has come over go back.
        if now && frame.is_multiple_of(RECHECK_FRAMES) {
            let owned: Vec<(u64, u64, Weak<Shadow>, u64)> = st
                .runs
                .0
                .iter()
                .filter_map(|(&from, run)| match &run.kind {
                    Kind::Owned { copy, id } => Some((from, run.to, copy.clone(), *id)),
                    _ => None,
                })
                .collect();
            for (from, to, copy, id) in owned {
                match copy.upgrade() {
                    None => {
                        st.runs.set(from, to, None);
                        st.moved = true;
                        ever_forget(id);
                        unguard.push((from, to));
                        COUNTS[GONE].fetch_add(1, Relaxed);
                    }
                    Some(c) if crate::shadow::others_over(&c, from, to) => {
                        st.give_back(&copy, from, to, false, frame, plain_back());
                        st.runs.set(from, to, Some(Kind::Refused { until: frame + RECHECK_FRAMES }));
                        st.moved = true;
                        unguard.push((from, to));
                        COUNTS[GIVEN_OTHERS].fetch_add(1, Relaxed);
                    }
                    Some(_) => {}
                }
            }
            // Units neither written nor refreshed for a while are forgotten.
            st.seen.retain(|_, s| s.faults > 0 || frame.saturating_sub(s.written.last.max(s.refreshed.last)) < 64);
        }
        // Given back, and the give-back in: as any copy's memory.
        let late = st.plain_now();
        if late > 0 {
            COUNTS[EVER_LATE].fetch_add(late, Relaxed);
        }
        published(st);
        save = std::mem::take(&mut st.to_save);
    }
    if wanted {
        WANTED.notify_one();
    }
    for (from, to) in unguard {
        crate::landreads::unguard_part(from as usize, to as usize);
    }
    if !save.is_empty() {
        write_kept(&save);
    }
}

/// New lines of the kept list, to its file.
fn write_kept(lines: &[String]) {
    use std::io::Write;
    let Some(path) = file() else {
        return;
    };
    let new = !path.exists();
    let opened = std::fs::OpenOptions::new().create(true).append(true).open(path);
    let mut out = match opened {
        Ok(out) => out,
        Err(e) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(error = %e, file = %path.display(), "the kept list of VICTORY_CARD_OWNS_ALL could not be written");
            }
            return;
        }
    };
    if new {
        let _ = writeln!(
            out,
            "# Title memory whose shader writes come back to title memory as ever (VICTORY_CARD_OWNS_ALL): the CPU read it.\n\
             # One range a line: <copy bytes>:<offset in the copy>+<bytes>, or <address>+<bytes>; then why. Read at the\n\
             # start of a run (lines of units refreshed or written often, from earlier builds, are not); lines may be removed."
        );
    }
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

/// Lines once in about 5 s (the frame-rate line's `frames` each second).
pub(crate) fn log(frames: f64) {
    if !enabled() {
        return;
    }
    static SUM: Mutex<(f64, Option<std::time::Instant>)> = Mutex::new((0.0, None));
    let frames = {
        let mut sum = SUM.lock().unwrap_or_else(|e| e.into_inner());
        sum.0 += frames;
        let began = *sum.1.get_or_insert_with(std::time::Instant::now);
        if began.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        let frames = sum.0.max(1.0);
        *sum = (0.0, Some(std::time::Instant::now()));
        frames
    };
    let c: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Relaxed)).collect();
    let per = |n: u64| n as f64 / frames;
    let mb = |n: u64| n as f64 / frames / (1 << 20) as f64;
    let frame = crate::frame::current();
    let (owned, copies, owned_bytes, kept, kept_bytes, seeded, sites, stretches, refused, written, (taken, keyed_kept, waiting), kept_by) = {
        let mut state = lock();
        let Some(st) = state.as_mut() else {
            return;
        };
        let owned = st.runs.owned();
        let mut ids: Vec<usize> = owned.iter().map(|o| o.2.as_ptr() as usize).collect();
        ids.sort_unstable();
        ids.dedup();
        let owned_bytes: u64 = owned.iter().map(|o| o.1 - o.0).sum();
        let kept: Vec<u64> = st.runs.0.iter().filter(|(_, r)| matches!(r.kind, Kind::Kept(_))).map(|(&a, r)| r.to - a).collect();
        // Kept now by why: bytes, and the 64 KiB units they meet.
        let mut kept_by = [(0u64, 0u64); 4];
        for (&a, r) in &st.runs.0 {
            let Kind::Kept(by) = r.kind else {
                continue;
            };
            let k = &mut kept_by[by as usize];
            k.0 += r.to - a;
            k.1 += r.to.div_ceil(BLOCK) - a / BLOCK;
        }
        let refused = st.runs.0.values().filter(|r| matches!(r.kind, Kind::Refused { .. })).count();
        let sites = std::mem::replace(&mut st.sites, Vec::with_capacity(SITES));
        // The units the title's CPU wrote most since the last line: block,
        // write faults, frames with one, of the last 64 frames how many.
        let mut written: Vec<(u64, u64, u64, u32)> = st
            .seen
            .iter()
            .filter(|(_, s)| s.faults > 0)
            .map(|(&b, s)| (b, s.faults, s.frames, s.written.at(frame).count_ones()))
            .collect();
        written.sort_unstable_by_key(|w| std::cmp::Reverse(w.1));
        let units = written.len();
        written.truncate(6);
        for s in st.seen.values_mut() {
            s.faults = 0;
            s.frames = 0;
        }
        // The copies whose refreshes took most by the dwords that changed:
        // number, what, whether view memory (as asked when it was decided).
        let mut taken: Vec<(u64, Taken, Option<bool>)> =
            st.taken.drain().filter(|(_, t)| t.bytes > 0).map(|(id, t)| (id, t, None)).collect();
        taken.sort_unstable_by_key(|t| std::cmp::Reverse(t.1.bytes));
        taken.truncate(6);
        for t in &mut taken {
            t.2 = st.views.get(&t.0).copied();
        }
        (
            owned.len(),
            ids.len(),
            owned_bytes,
            kept.len(),
            kept.iter().sum::<u64>(),
            st.seeded,
            sites,
            st.runs.0.len(),
            refused,
            (units, written),
            (taken, st.seeded_keyed, (st.leaving.len(), st.plain.len(), st.back.iter().filter(|b| b.leaving.is_some()).count())),
            kept_by,
        )
    };
    // (Asked here, out of the lock, of a copy not asked about yet.)
    let taken: Vec<String> = taken
        .into_iter()
        .map(|(_, t, view)| {
            let view = view.unwrap_or_else(|| mapped(t.start + t.len / 2));
            format!(
                "{:#x}+{:#x} {:.2} MB {:.3} ms in {:.1} parts, {:.0} pages of which {:.0} with no byte changed, write faults in \
                 its owned units {} since the last line, view memory {}",
                t.start,
                t.len,
                mb(t.bytes),
                t.ns as f64 / frames / 1e6,
                per(t.parts),
                per(t.pages),
                per(t.same),
                t.faults,
                if view { "yes" } else { "no" },
            )
        })
        .collect();
    let ours = crate::landreads::our_faults();
    let (ever, ever_bytes) = {
        let ever = EVER.read().unwrap_or_else(|e| e.into_inner());
        (ever.len(), ever.iter().map(|e| e.1 - e.0).sum::<u64>())
    };
    let (rearm_ns, rearmed) = crate::landreads::frame_cost();
    let ms = |ns: u64| ns as f64 / frames / 1e6;
    let (written_units, written) = written;
    let written: Vec<String> =
        written.iter().map(|(b, faults, n, of64)| format!("{b:#x} {faults} faults in {n} frames ({of64} of the last 64)")).collect();
    let mut by: std::collections::BTreeMap<(u8, usize), (u64, u64, u32)> = std::collections::BTreeMap::new();
    for (page, tid, site, who) in sites {
        let e = by.entry((who, site)).or_insert((page, 0, tid));
        e.1 += 1;
    }
    let mut by: Vec<((u8, usize), (u64, u64, u32))> = by.into_iter().collect();
    by.sort_unstable_by_key(|s| std::cmp::Reverse(s.1.1));
    let sites: Vec<String> = by
        .iter()
        .take(6)
        .map(|((who, site), (page, n, tid))| {
            format!(
                "{page:#x} {n}x by {} at {} on thread {tid} ({})",
                Who::from_u8(*who).map_or("?", Who::name),
                crate::landreads::place(*site),
                crate::landreads::thread_name(*tid)
            )
        })
        .collect();
    tracing::info!(
        "card-owned by the general rule, per frame (VICTORY_CARD_OWNS_ALL, in force now: {}): {:.1} MB in {owned} ranges of \
         {copies} copies kept on the card, read guard on their pages; {:.1} declarations left on the card, {:.1} MB a frame of \
         declared shader writes not compared, not fetched and not landed (each list once); 64 KiB units newly kept {:.2}, \
         refused for another copy over them {:.2}, for pages the guard cannot hold {:.2}; {:.1} MB declared on the kept list's \
         ranges; guard faults on owned memory {:.2} a frame: reads by the title or a library {:.2} (since the last line: the \
         card's bytes in time {}, late {}), since the last line writes {}, refreshes and landings of ours {}, other reads by \
         code of ours {} (these get the older bytes); ranges given back since the last line {}: read by the CPU {}, read by a \
         step of ours on the CPU {}, another copy came over them {}, the A/B \
         phase went off {} (and {} of copies gone forgotten); fetched for reads {} times, {:.2} MB, {:.2} MB of it put into \
         title memory, {:.1} ms waited for the card, {} fetches failed; kept list (\"the CPU reads it\"): {kept} ranges, {:.1} \
         MB, {seeded} from the file by address; kept now by the file's lines (reads in earlier runs) {:.1} MB in {} units, by reads \
         in this run {:.1} MB in {} units, by the leave rule in this run (not on the file) {:.1} MB in {} units; kernel accesses \
         for the title (a file, DirectStorage, a socket) over owned memory since the last line {} ({} units given back first): \
         given back in time {}, late (after {} ms; the access may fail once) {}{}",
        if on() { "yes" } else { "no" },
        owned_bytes as f64 / (1 << 20) as f64,
        per(c[DECLS]),
        mb(c[BYTES]),
        per(c[OWNED_NEW]),
        per(c[REFUSED_OTHERS]),
        per(c[REFUSED_GUARD]),
        mb(c[KEPT_BYTES]),
        per(c[IN_TIME] + c[LATE] + c[WRITES] + c[MARKED] + c[OURS_READS]),
        per(c[IN_TIME] + c[LATE]),
        c[IN_TIME],
        c[LATE],
        c[WRITES],
        c[MARKED],
        c[OURS_READS],
        c[GIVEN_READ] + c[GIVEN_STEP] + c[GIVEN_OTHERS] + c[GIVEN_AB] + c[GIVEN_WRITTEN] + c[GIVEN_REFRESHED],
        c[GIVEN_READ],
        c[GIVEN_STEP],
        c[GIVEN_OTHERS],
        c[GIVEN_AB],
        c[GONE],
        c[FETCHES],
        c[FETCHED] as f64 / (1 << 20) as f64,
        c[PUT] as f64 / (1 << 20) as f64,
        c[WAITED] as f64 / 1000.0,
        c[FAILED],
        kept_bytes as f64 / (1 << 20) as f64,
        kept_by[KeptBy::File as usize].0 as f64 / (1 << 20) as f64,
        kept_by[KeptBy::File as usize].1,
        kept_by[KeptBy::Read as usize].0 as f64 / (1 << 20) as f64,
        kept_by[KeptBy::Read as usize].1,
        kept_by[KeptBy::Left as usize].0 as f64 / (1 << 20) as f64,
        kept_by[KeptBy::Left as usize].1,
        c[KERNEL_IN_TIME] + c[KERNEL_LATE],
        c[KERNEL_UNITS],
        c[KERNEL_IN_TIME],
        KERNEL_WAIT.as_millis(),
        c[KERNEL_LATE],
        if sites.is_empty() { String::new() } else { format!("; reads seen: {}", sites.join("; ")) },
    );
    tracing::info!(
        "the general rule's own work, ms a frame (VICTORY_CARD_OWNS_ALL): declarations cut {:.3} ({:.1} a frame, {:.1} fast: with \
         no lock, on memory all decided (owned by their copy, kept, refused) {:.3} ms; {:.1} slow: under the state's lock {:.3} ms; \
         units met undecided and left so, being decided in part, {:.1} a frame), the steps' look {:.3} ({:.1} a frame, fetches not \
         counted), refreshes of \
         its memory by the dwords that changed {:.3} for {:.2} MB, {:.0} pages a frame of which {:.0} with no byte changed \
         (threads together; {ever} stretches of {:.1} MB ever kept and taken so until given back and in, {} let go after their \
         fetch, {} once their give-back was in without one (VICTORY_CARD_OWNS_ALL_PLAIN_BACK: {}), {} give-backs waiting for \
         that; {} refreshes not told by copy); refreshes' faults on our read guard {:.1} a frame (a 4 KiB page each, its guard off and \
         on again), guards taken off for refreshes a stretch at a time {:.1} times for {:.0} pages a frame, {:.0} guarded again, \
         {:.3} ms (VICTORY_CARD_OWNS_ALL_OPEN: {}) in {:.1} changes of protection and {:.1} questions of the system's regions a \
         frame, {:.1} runs a frame guarded again after title memory changed meanwhile (VICTORY_GUARD_AGAIN_REGIONS: {}), guard \
         faults of ours with no record {:.1} a frame; guards set again on every \
         guarded range {:.3} for {:.1} pages a frame; stretches decided {stretches} ({refused} refused), refusals run out and \
         looked at again {}, units refused for view memory {:.2} a frame (VICTORY_CARD_OWNS_ALL_VIEWS: {}), units kept by the \
         list's lines by copy length {} ({keyed_kept} in the run); write faults on owned memory {:.2} a frame in {written_units} \
         units of 64 KiB, {} not told by unit, most: {}; left the rule ({}; {}): refreshed often {}, written often {}, \
         by the batch {} units as {} runs in {} frames, {} runs in title memory and kept from then on ({} runs owned and \
         guarded until their whole fetch is in), {} units waiting their turn",
        ms(c[DECL_NS]),
        per(c[DECL_CALLS]),
        per(c[DECL_FAST]),
        ms(c[DECL_FAST_NS]),
        per(c[DECL_CALLS].saturating_sub(c[DECL_FAST])),
        ms(c[DECL_NS].saturating_sub(c[DECL_FAST_NS])),
        per(c[PART_DECIDED]),
        ms(c[STEP_NS]),
        per(c[STEP_CALLS]),
        ms(c[TAKE_NS]),
        mb(c[TAKE_BYTES]),
        per(c[TAKE_PAGES]),
        per(c[TAKE_SAME]),
        ever_bytes as f64 / (1 << 20) as f64,
        c[EVER_DROPPED],
        c[EVER_LATE],
        if plain_back() { "on" } else { "off" },
        waiting.1,
        c[TAKES_LOST],
        per(ours[0]),
        per(ours[2]),
        per(ours[3]),
        per(ours[4]),
        ms(ours[5]),
        if open_stretches() { "on" } else { "off" },
        per(ours[6]),
        per(ours[7]),
        per(ours[8]),
        if crate::landreads::guard_again_by_regions() { "a region at a time" } else { "a page at a time" },
        per(ours[1]),
        ms(rearm_ns),
        rearmed as f64 / frames,
        c[REFUSED_AGAIN],
        per(c[REFUSED_VIEW]),
        if own_views() { "owned too" } else { "not owned" },
        c[KEPT_KEYED],
        per(c[WRITES]),
        c[WRITES_LOST],
        if written.is_empty() { "none".to_string() } else { written.join(", ") },
        leave_text(),
        if leave_by_fetcher() {
            "each fetched first by the thread that fetches for reads (VICTORY_CARD_OWNS_ALL_LEAVE_BY=fetcher)".to_string()
        } else {
            format!(
                "as one batch a frame, {} units at most, fetched whole with the next submission, owned and guarded until that is in",
                leave_most()
            )
        },
        c[GIVEN_REFRESHED],
        c[GIVEN_WRITTEN],
        c[LEFT_UNITS],
        c[LEFT_RUNS],
        c[LEFT_FRAMES],
        c[LEFT_IN],
        waiting.2,
        waiting.0,
    );
    // The refreshes by the dwords that changed, by 64 KiB piece: of memory
    // the copy owns now, or only ever kept; told written by whom.
    let pieces: Vec<[u64; 2]> = BY_PIECE.iter().map(|n| [n[0].swap(0, Relaxed), n[1].swap(0, Relaxed)]).collect();
    if pieces.iter().any(|n| n[0] > 0) {
        let side = |k: usize| {
            let p = &pieces[k..k + 3];
            format!(
                "{:.1} pieces a frame ({:.1} with no byte changed): told by the kernel's asking {:.1} ({:.1}), by a fault on our read \
                 guard (the title's CPU; a write, as a rule) {:.1} ({:.1}), by a landing of ours {:.1} ({:.1})",
                per(p.iter().map(|n| n[0]).sum()),
                per(p.iter().map(|n| n[1]).sum()),
                per(p[TOLD_ASKING][0]),
                per(p[TOLD_ASKING][1]),
                per(p[TOLD_GUARD][0]),
                per(p[TOLD_GUARD][1]),
                per(p[TOLD_LANDING][0]),
                per(p[TOLD_LANDING][1]),
            )
        };
        tracing::info!(
            "the general rule's refreshes by the dwords that changed, by piece of 64 KiB (VICTORY_CARD_OWNS_ALL): of units its \
             copy owns now {}; of memory ever kept and not owned now {}",
            side(0),
            side(3),
        );
    }
    let s: Vec<u64> = SKIPPABLE.iter().map(|n| n.swap(0, Relaxed)).collect();
    if skip_count() {
        tracing::info!(
            "the general rule's pieces a skip could leave unread (VICTORY_CARD_OWNS_SKIP=count: owned now, no fault on our \
             guard, no landing since the last look; still read and compared): {:.1} a frame ({:.2} MB), of them changed all \
             the same (a skip's false clean) {:.2} a frame ({:.3} MB), {} in all since the last line",
            per(s[0]),
            mb(s[1]),
            per(s[2]),
            mb(s[3]),
            s[2],
        );
    }
    if !taken.is_empty() {
        tracing::info!(
            "the general rule's memory refreshed by the dwords that changed, the copies that took most, per frame \
             (VICTORY_CARD_OWNS_ALL): {}",
            taken.join("; ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(id: u64) -> Option<Kind> {
        Some(Kind::Owned { copy: Weak::new(), id })
    }

    fn said(runs: &Runs) -> Vec<(u64, u64, &'static str, u64)> {
        runs.0
            .iter()
            .map(|(&a, r)| match r.kind {
                Kind::Owned { id, .. } => (a, r.to, "owned", id),
                Kind::Refused { until } => (a, r.to, "refused", until),
                Kind::Kept(by) => (a, r.to, "kept", by as u64),
            })
            .collect()
    }

    #[test]
    fn the_kept_list_is_read_with_its_reasons_and_comments() {
        let text = "# a comment\n0xd6b610000+0x10000 read by the title's code at title+0x1234\n\n  65536+4096 why\n\
                    0x20000+0x10000\nnonsense\n0x1000+0 empty\n0x30000+0x10 \n0x30008+0x10 overlapping\n0xffffffffffff+0x10\n";
        assert_eq!(
            parse_kept(text),
            vec![(0x10000, 0x11000), (0x20000, 0x30000), (0x30000, 0x30018), (0xd6b610000, 0xd6b620000)]
        );
        assert!(parse_kept("").is_empty());
    }

    #[test]
    fn stretches_split_join_and_are_found() {
        let mut runs = Runs::default();
        runs.set(0x10000, 0x20000, owned(1));
        runs.set(0x20000, 0x30000, owned(1));
        // One copy's touching stretches are one; another's stay apart.
        runs.set(0x30000, 0x40000, owned(2));
        assert_eq!(said(&runs), vec![(0x10000, 0x30000, "owned", 1), (0x30000, 0x40000, "owned", 2)]);
        // A unit of it goes to the kept list: the stretch is cut around it.
        runs.set(0x18000, 0x20000, Some(Kind::Kept(KeptBy::File)));
        assert_eq!(
            said(&runs),
            vec![(0x10000, 0x18000, "owned", 1), (0x18000, 0x20000, "kept", 0), (0x20000, 0x30000, "owned", 1), (0x30000, 0x40000, "owned", 2)]
        );
        assert!(runs.owned_at(0x17fff).is_some());
        assert!(runs.owned_at(0x18000).is_none());
        assert!(runs.owned_at(0x40000).is_none());
        assert_eq!(runs.owned_at(0x3ffff).map(|(a, r)| (a, r.to)), Some((0x30000, 0x40000)));
        // What meets a range, in order, cut to nothing else.
        let met: Vec<(u64, u64)> = runs.meeting(0x17000, 0x21000).into_iter().map(|m| (m.0, m.1)).collect();
        assert_eq!(met, vec![(0x10000, 0x18000), (0x18000, 0x20000), (0x20000, 0x30000)]);
        assert!(runs.meeting(0x40000, 0x50000).is_empty());
        assert!(runs.meeting(0x0, 0x10000).is_empty());
        // Back to undecided, across stretches.
        runs.set(0x14000, 0x34000, None);
        assert_eq!(said(&runs), vec![(0x10000, 0x14000, "owned", 1), (0x34000, 0x40000, "owned", 2)]);
        // Owned again where it was cut out: joined with its neighbour.
        runs.set(0x14000, 0x20000, owned(1));
        assert_eq!(said(&runs), vec![(0x10000, 0x20000, "owned", 1), (0x34000, 0x40000, "owned", 2)]);
        // A refusal between two of one copy keeps them apart.
        runs.set(0x20000, 0x30000, Some(Kind::Refused { until: 9 }));
        runs.set(0x30000, 0x34000, owned(1));
        assert_eq!(
            said(&runs),
            vec![(0x10000, 0x20000, "owned", 1), (0x20000, 0x30000, "refused", 9), (0x30000, 0x34000, "owned", 1), (0x34000, 0x40000, "owned", 2)]
        );
        assert_eq!(runs.owned().len(), 3);
    }

    /// A refresh finds the parts of its range the rule ever kept for its
    /// copy, joined and cut to the range, and nothing of other copies'.
    #[test]
    fn a_refresh_finds_what_was_ever_kept_of_its_copy() {
        // (Numbers no copy of another test has.)
        let (id, other) = (u64::MAX - 7, u64::MAX - 8);
        ever_add(0x10000, 0x30000, id);
        ever_add(0x50000, 0x60000, id);
        ever_add(0x30000, 0x40000, id);
        ever_add(0x40000, 0x50000, other);
        assert_eq!(kept_parts(id, 0x20000, 0x58000), vec![(0x20000, 0x40000), (0x50000, 0x58000)]);
        assert!(kept_parts(id, 0x40000, 0x50000).is_empty());
        assert_eq!(kept_parts(other, 0x0, 0x100000), vec![(0x40000, 0x50000)]);
        assert!(kept_parts(id, 0x60000, 0x60000).is_empty());
        ever_forget(id);
        ever_forget(other);
        assert!(kept_parts(id, 0x0, 0x100000).is_empty());
    }

    /// The frames of 64 something happened in, as they pass.
    #[test]
    fn a_window_holds_the_last_64_frames() {
        let mut w = Window::default();
        assert_eq!(w.at(100), 0);
        w.add(100);
        w.add(100);
        w.add(103);
        assert_eq!(w.at(103).count_ones(), 2);
        assert_eq!(w.at(103), 0b1001);
        // Later: the same frames, further back.
        assert_eq!(w.at(110), 0b1001 << 7);
        // Frame 100 is the first of the 64 up to 163, out of those up to
        // 164; 103 is out of those up to 167.
        assert_eq!(w.at(163).count_ones(), 2);
        assert_eq!(w.at(164).count_ones(), 1);
        assert_eq!(w.at(166).count_ones(), 1);
        assert_eq!(w.at(167).count_ones(), 0);
        // An earlier frame told late goes into its place.
        w.add(101);
        assert_eq!(w.at(103), 0b1101);
        // Asked of a frame before its last: what was up to then.
        assert_eq!(w.at(101), 0b11);
        // After a long gap only the new frame.
        w.add(1000);
        assert_eq!(w.at(1000), 1);
        // A frame told late past 64 back is left out.
        w.add(900);
        assert_eq!(w.at(1000), 1);
    }

    /// By round 12's rule a unit leaves when it was refreshed or written in
    /// `n` of the last 64 frames (a frame with both counted once), never with
    /// `n` 0.
    #[test]
    fn a_unit_leaves_after_n_of_64_frames() {
        let t = Leave::Touched;
        let (mut r, mut w) = (Window::default(), Window::default());
        for f in [10, 20, 30] {
            r.add(f);
        }
        w.add(30);
        assert_eq!(leaves(t(4), &r, &w, 30), None);
        assert_eq!(leaves(t(3), &r, &w, 30), Some((3, 1)));
        w.add(31);
        assert_eq!(leaves(t(4), &r, &w, 31), Some((3, 2)));
        assert_eq!(leaves(t(0), &r, &w, 31), None);
        // 64 frames on, frame 10 is out of the window: three left.
        assert_eq!(leaves(t(4), &r, &w, 74), None);
        assert_eq!(leaves(t(3), &r, &w, 74), Some((2, 2)));
        // Written alone, in 4 of 64.
        let mut only = Window::default();
        for f in [1, 2, 60, 64] {
            only.add(f);
        }
        assert_eq!(leaves(t(4), &Window::default(), &only, 64), Some((0, 4)));
        assert_eq!(leaves(t(4), &Window::default(), &only, 65), None);
    }

    /// By round 13's rule only write faults count: a unit refreshed every
    /// frame stays, one written in `n` of the last 64 frames leaves.
    #[test]
    fn a_unit_leaves_for_writes_alone() {
        let wr = Leave::Written;
        let (mut r, mut w) = (Window::default(), Window::default());
        for f in 0..64 {
            r.add(f);
        }
        assert_eq!(leaves(wr(1), &r, &w, 63), None);
        for f in (0..64).step_by(2) {
            w.add(f);
        }
        assert_eq!(leaves(wr(33), &r, &w, 62), None);
        assert_eq!(leaves(wr(32), &r, &w, 62), Some((63, 32)));
        // (The same frames by round 12's rule: every one of them.)
        assert_eq!(leaves(Leave::Touched(64), &r, &w, 63), Some((64, 32)));
        // A frame on, the first write is out of the window.
        assert_eq!(leaves(wr(32), &r, &w, 64), None);
        assert_eq!(leaves(wr(0), &r, &w, 62), None);
    }

    /// Parts join into runs per copy where they touch or overlap, apart
    /// where not; the parts' order does not matter.
    #[test]
    fn parts_join_into_runs_per_copy() {
        let part = |a: u64, b: u64, id: u64| (a, b, Weak::<Shadow>::new(), id);
        let runs = join_parts(vec![
            part(0x30000, 0x40000, 1),
            part(0x10000, 0x20000, 1),
            part(0x20000, 0x30000, 2),
            part(0x20000, 0x30000, 1),
            part(0x50000, 0x60000, 1),
            part(0x30000, 0x38000, 2),
        ]);
        let got: Vec<(u64, u64, u64)> = runs.iter().map(|r| (r.0, r.1, r.3)).collect();
        assert_eq!(got, vec![(0x10000, 0x40000, 1), (0x50000, 0x60000, 1), (0x20000, 0x38000, 2)]);
        assert!(join_parts(Vec::new()).is_empty());
    }

    /// What a copy does not own of a stretch: around its owned stretches,
    /// whatever else is decided there.
    #[test]
    fn what_a_copy_does_not_own_is_found() {
        let mut runs = Runs::default();
        runs.set(0x10000, 0x20000, owned(1));
        runs.set(0x20000, 0x30000, owned(2));
        runs.set(0x30000, 0x38000, Some(Kind::Kept(KeptBy::Left)));
        runs.set(0x40000, 0x50000, owned(1));
        assert_eq!(not_owned_by(&runs, 1, 0x0, 0x60000), vec![(0x0, 0x10000), (0x20000, 0x40000), (0x50000, 0x60000)]);
        assert_eq!(not_owned_by(&runs, 1, 0x18000, 0x48000), vec![(0x20000, 0x40000)]);
        assert!(not_owned_by(&runs, 1, 0x10000, 0x20000).is_empty());
        assert_eq!(not_owned_by(&runs, 3, 0x0, 0x60000), vec![(0x0, 0x60000)]);
    }

    /// Units that met the leave rule begin to leave as one batch a frame, at
    /// most [`leave_most`] that are still owned (16 by default) and not
    /// leaving already, joined into runs per copy: given back (declared with
    /// the next submissions, fetched whole with the first), and owned and
    /// guarded still; the rest wait their turn. Once the submission that
    /// fetched a run whole has finished, what of the run its copy still owns
    /// is kept for the run and its guards go; declared a while longer, then
    /// what of it is not owned again goes from what its copy ever kept.
    #[test]
    fn leaving_units_go_in_batches_and_stay_owned_until_in() {
        const B: u64 = BLOCK;
        let start = 0x7e00_0000_0000u64;
        let copy = Shadow::unbacked(start, std::ptr::null_mut(), 32 * B, true);
        let other = Shadow::unbacked(start + 20 * B, std::ptr::null_mut(), B, true);
        let (id, other_id) = (copy.id(), other.id());
        let mut st = State::new();
        st.runs.set(start, start + 20 * B, Some(Kind::Owned { copy: Arc::downgrade(&copy), id }));
        st.runs.set(start + 20 * B, start + 21 * B, Some(Kind::Owned { copy: Arc::downgrade(&other), id: other_id }));
        ever_add(start, start + 20 * B, id);
        // Unit 30 is owned by none (given back meanwhile): no turn of the
        // batch's.
        for k in [0, 1, 2, 5, 6, 20, 30] {
            st.leaving.insert(start + k * B, (1, 40));
        }
        for k in 7..20 {
            st.leaving.insert(start + k * B, (40, 1));
        }
        assert_eq!(leave_most(), 16);
        let owned_all = vec![
            (start, start + 20 * B, "owned", id),
            (start + 20 * B, start + 21 * B, "owned", other_id),
        ];
        assert_eq!(st.leave_batch(100), (16, 2));
        // Nothing changed of what is decided: owned (and guarded) still.
        assert_eq!(said(&st.runs), owned_all);
        let backs: Vec<(u64, u64, Option<u64>, bool, u64)> =
            st.back.iter().map(|b| (b.from, b.to, b.leaving, b.whole_asked, b.until)).collect();
        assert_eq!(
            backs,
            vec![
                (start, start + 3 * B, Some(id), false, 100 + BACK_FRAMES),
                (start + 5 * B, start + 18 * B, Some(id), false, 100 + BACK_FRAMES),
            ]
        );
        assert_eq!(st.leaving.len(), 4);
        assert!(st.plain.is_empty());
        // The next frame's batch: the rest, the other copy's apart; unit 2
        // met the rule again and is leaving already: no turn.
        st.leaving.insert(start + 2 * B, (1, 40));
        assert_eq!(st.leave_batch(101), (3, 2));
        assert!(st.leaving.is_empty());
        assert_eq!(st.back.len(), 4);
        // No submission has asked for the whole fetch yet: nothing is in.
        let mut unguard = Vec::new();
        assert_eq!(st.leave_landed(102, 1000, &mut unguard), 0);
        // Submissions 7 (the first two) and 9 (the rest) fetch them whole.
        for (k, b) in st.back.iter_mut().enumerate() {
            b.whole_asked = true;
            b.asked_in = if k < 2 { 7 } else { 9 };
        }
        assert_eq!(st.leave_landed(102, 6, &mut unguard), 0);
        assert_eq!(said(&st.runs), owned_all);
        // Unit 1 was read by the title meanwhile and given back by the
        // thread that fetches for reads: not the batch's any more.
        let read = KeptBy::Read as u64;
        st.runs.set(start + B, start + 2 * B, Some(Kind::Kept(KeptBy::Read)));
        assert_eq!(st.leave_landed(103, 7, &mut unguard), 3);
        assert_eq!(unguard, vec![(start, start + B), (start + 2 * B, start + 3 * B), (start + 5 * B, start + 18 * B)]);
        let left = KeptBy::Left as u64;
        assert_eq!(
            said(&st.runs),
            vec![
                (start, start + B, "kept", left),
                (start + B, start + 2 * B, "kept", read),
                (start + 2 * B, start + 3 * B, "kept", left),
                (start + 3 * B, start + 5 * B, "owned", id),
                (start + 5 * B, start + 18 * B, "kept", left),
                (start + 18 * B, start + 20 * B, "owned", id),
                (start + 20 * B, start + 21 * B, "owned", other_id),
            ]
        );
        // Those in are declared a while longer; the others still wait.
        let waiting: Vec<(Option<u64>, u64)> = st.back.iter().map(|b| (b.leaving, b.until)).collect();
        assert_eq!(
            waiting,
            vec![(None, 103 + BACK_FRAMES), (None, 103 + BACK_FRAMES), (Some(id), 101 + BACK_FRAMES), (Some(other_id), 101 + BACK_FRAMES)]
        );
        unguard.clear();
        assert_eq!(st.leave_landed(104, 9, &mut unguard), 2);
        assert_eq!(unguard, vec![(start + 18 * B, start + 20 * B), (start + 20 * B, start + 21 * B)]);
        assert!(!st.going_over(start, start + 32 * B));
        assert_eq!(st.plain.len(), 5);
        // Declared with the submissions still: nothing goes.
        assert_eq!(st.plain_now(), 0);
        assert_eq!(kept_parts(id, start as usize, (start + 32 * B) as usize).len(), 1);
        // The give-backs are done with; a landing over unit 0 is to come.
        // Unit 2 is owned again meanwhile: it keeps the dwords. (The other
        // copy's stretch goes too: nothing of it was ever kept.)
        st.back.clear();
        copy.pending_for_test(Some((start as usize, (start + B) as usize)));
        st.runs.set(start + 2 * B, start + 3 * B, Some(Kind::Owned { copy: Arc::downgrade(&copy), id }));
        assert_eq!(st.plain_now(), 3);
        let at = |a: u64, b: u64| ((start + a * B) as usize, (start + b * B) as usize);
        assert_eq!(kept_parts(id, start as usize, (start + 32 * B) as usize), vec![at(0, 5)]);
        assert_eq!(st.plain.len(), 1);
        copy.pending_for_test(None);
        assert_eq!(st.plain_now(), 1);
        assert_eq!(kept_parts(id, start as usize, (start + 32 * B) as usize), vec![at(1, 5)]);
        assert!(st.plain.is_empty());
        ever_forget(id);
        ever_forget(other_id);
    }

    /// Kept-list lines by a copy's length and the offset in it are read
    /// back as written, joined, beside lines by address, and met by offset.
    #[test]
    fn the_kept_list_is_kept_by_copy_length_and_offset() {
        let line = kept_line(0xd6b610000, 0x66042c0, 0xd6b730000, 0xd6b740000, "read by the title's code at title+0x1234");
        assert_eq!(line, "0x66042c0:0x120000+0x10000 read by the title's code at title+0x1234 (at 0xd6b730000)");
        let text = format!(
            "# comment\n{line}\n0x66042c0:0x130000+0x10000 refreshed often\n0x1000000:0x0+0x10000\n0x10000+0x1000 by address\n\
             0x10000:0xf000+0x2000 past the copy's end\n0x20000:x+0x10 nonsense\n0x20000:0x10+0 empty\n"
        );
        let keyed = parse_keyed(&text);
        assert_eq!(keyed.len(), 2);
        assert_eq!(keyed[&0x66042c0], vec![(0x120000, 0x140000)]);
        assert_eq!(keyed[&0x1000000], vec![(0x0, 0x10000)]);
        // Lines by address are read as before, keyed lines left out there.
        assert_eq!(parse_kept(&text), vec![(0x10000, 0x11000)]);
        // Met by the offset in a copy of that length, wherever it lies.
        let lines = &keyed[&0x66042c0];
        assert!(keyed_meets(lines, 0x13f000, 0x150000));
        assert!(!keyed_meets(lines, 0x140000, 0x150000));
        assert!(!keyed_meets(lines, 0x100000, 0x120000));
        assert!(keyed.get(&0x6604000).is_none());
    }

    /// What a copy owns whole, by the stretches published, and nothing if
    /// any of it is another's or no one's.
    #[test]
    fn a_declaration_owned_whole_is_found_without_the_state() {
        use Decided::Owned;
        let now = [(0x10000, 0x20000, Owned(1)), (0x20000, 0x30000, Owned(1)), (0x30000, 0x40000, Owned(2)), (0x50000, 0x60000, Owned(1))];
        assert_eq!(settled(&now, 1, 0x18000, 0x28000, 0), Some((vec![(0x18000, 0x20000), (0x20000, 0x28000)], 0)));
        assert_eq!(settled(&now, 1, 0x10000, 0x20000, 0), Some((vec![(0x10000, 0x20000)], 0)));
        assert_eq!(settled(&now, 1, 0x28000, 0x38000, 0), None);
        assert_eq!(settled(&now, 2, 0x30000, 0x38000, 0), Some((vec![(0x30000, 0x38000)], 0)));
        assert_eq!(settled(&now, 1, 0x48000, 0x58000, 0), None);
        assert_eq!(settled(&now, 1, 0x60000, 0x70000, 0), None);
        assert_eq!(settled(&[], 1, 0x0, 0x1000, 0), None);
    }

    /// Lines of units that left the rule for being refreshed or written
    /// often are not read (counted), a range named again is read once, and
    /// lines of reads are read as ever.
    #[test]
    fn the_kept_list_leaves_out_what_left_by_the_rule_and_repeats() {
        let read = kept_line(0xd6b610000, 0x66042c0, 0xd6b730000, 0xd6b740000, "read by the title's code at title+0x1234");
        let refreshed = kept_line(
            0xd6b610000,
            0x66042c0,
            0xd6b750000,
            0xd6b760000,
            "refreshed by the dwords that changed in 9 of 64 frames (written by the CPU in 0)",
        );
        let written = kept_line(
            0xd6b610000,
            0x66042c0,
            0xd6b770000,
            0xd6b780000,
            "written by the CPU in 5 of 64 frames (refreshed by the dwords that changed in 1)",
        );
        let text = format!(
            "# comment\n{read}\n{refreshed}\n{written}\n{read}\n{refreshed}\n0x10000+0x1000 read by a step of ours\n\
             0x10000+0x1000 read by a step of ours\n0x30000+0x1000 written by the CPU in 4 of 64 frames\n\
             0x1000000:0x0+0x10000 read by the title's code\n"
        );
        let loaded = parse_list(&text);
        assert_eq!(loaded.lines, 9);
        assert_eq!(loaded.ignored, 4);
        assert_eq!(loaded.duplicates, 2);
        assert_eq!(loaded.keyed.len(), 2);
        assert_eq!(loaded.keyed[&0x66042c0], vec![(0x120000, 0x130000)]);
        assert_eq!(loaded.keyed[&0x1000000], vec![(0x0, 0x10000)]);
        assert_eq!(loaded.by_address, vec![(0x10000, 0x11000)]);
        assert!(left_by_rule(&refreshed) && left_by_rule(&written));
        assert!(!left_by_rule(&read));
        // (A range alone, with no why, is read.)
        assert!(!left_by_rule("0x10000+0x1000"));
        // Met by a binary search as by looking at each line.
        let lines = [(0x0, 0x10000), (0x20000, 0x30000), (0x50000, 0x60000)];
        for from in (0..0x70000u64).step_by(0x4000) {
            for to in (from + 0x1000..0x71000).step_by(0x6000) {
                let each = lines.iter().any(|&(a, b)| a < to && from < b);
                assert_eq!(keyed_meets(&lines, from, to), each, "{from:#x}..{to:#x}");
            }
        }
    }

    /// Kept stretches that touch are one if kept for one reason; for
    /// another they stay apart, and refusals stay apart.
    #[test]
    fn kept_stretches_of_one_reason_are_one() {
        let mut runs = Runs::default();
        for k in 0..4u64 {
            runs.set(0x10000 + k * BLOCK, 0x20000 + k * BLOCK, Some(Kind::Kept(KeptBy::File)));
        }
        runs.set(0x50000, 0x60000, Some(Kind::Kept(KeptBy::Left)));
        runs.set(0x60000, 0x70000, Some(Kind::Refused { until: 3 }));
        runs.set(0x70000, 0x80000, Some(Kind::Refused { until: 3 }));
        assert_eq!(
            said(&runs),
            vec![
                (0x10000, 0x50000, "kept", KeptBy::File as u64),
                (0x50000, 0x60000, "kept", KeptBy::Left as u64),
                (0x60000, 0x70000, "refused", 3),
                (0x70000, 0x80000, "refused", 3),
            ]
        );
        assert!(runs.meets(0x4ffff, 0x50000) && runs.meets(0x0, 0x10001));
        assert!(!runs.meets(0x0, 0x10000) && !runs.meets(0x80000, 0x90000));
    }

    /// A declaration over memory all decided (owned by its copy, kept,
    /// refused with time left) is cut alike from the published stretches
    /// (no lock) and from the state's (under the lock), and the published
    /// ones answer exactly when the state's need nothing decided or undone.
    #[test]
    fn a_declaration_is_cut_alike_with_and_without_the_lock() {
        // Owned by copy 1 and kept, as after a leave: both paths.
        let mut runs = Runs::default();
        runs.set(0x10000, 0x40000, owned(1));
        runs.set(0x20000, 0x30000, Some(Kind::Kept(KeptBy::Left)));
        runs.set(0x40000, 0x60000, Some(Kind::Kept(KeptBy::File)));
        runs.set(0x60000, 0x70000, Some(Kind::Refused { until: 10 }));
        let now = decided_list(&runs);
        let s = sort_out(&runs, 1, 0x18000, 0x68000, 5);
        assert!(s.gaps.is_empty() && s.stale.is_empty() && s.others.is_empty());
        assert_eq!(s.mine, vec![(0x18000, 0x20000), (0x30000, 0x40000)]);
        assert_eq!(s.kept, 0x10000 + 0x20000);
        assert_eq!(settled(&now, 1, 0x18000, 0x68000, 5), Some((s.mine.clone(), s.kept)));
        assert_eq!(
            crate::cardowns::cut(s.mine.iter().copied(), 0x18000, 0x50000),
            Some((vec![(0x20000, 0x10000), (0x40000, 0x28000)], 0x18000))
        );
        // The refusal run out, a gap, another copy's: the lock.
        assert_eq!(settled(&now, 1, 0x18000, 0x68000, 10), None);
        assert_eq!(settled(&now, 1, 0x68000, 0x78000, 5), None);
        assert_eq!(settled(&now, 2, 0x18000, 0x20000, 5), None);
        // All kept: nothing left on the card either way.
        assert_eq!(settled(&now, 1, 0x40000, 0x60000, 5), Some((vec![], 0x20000)));
        assert_eq!(crate::cardowns::cut(std::iter::empty(), 0x40000, 0x20000), None);
        // Any stretches, any declaration, any frame.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..300 {
            let mut runs = Runs::default();
            for _ in 0..12 {
                let a = next() % 48;
                let b = (a + 1 + next() % 8).min(48);
                let kind = match next() % 7 {
                    0 => None,
                    1 => Some(Kind::Kept(KeptBy::File)),
                    2 => Some(Kind::Kept(KeptBy::Left)),
                    3 => Some(Kind::Refused { until: next() % 20 }),
                    4 => owned(2),
                    _ => owned(1),
                };
                runs.set(a * 0x4000, b * 0x4000, kind);
            }
            let now = decided_list(&runs);
            for _ in 0..20 {
                let a = next() % (48 * 0x4000);
                let b = (a + 1 + next() % 0x30000).min(48 * 0x4000);
                let frame = next() % 20;
                let s = sort_out(&runs, 1, a, b, frame);
                let clean = s.gaps.is_empty() && s.stale.is_empty() && s.others.is_empty();
                let fast = settled(&now, 1, a, b, frame);
                assert_eq!(fast.is_some(), clean, "{a:#x}..{b:#x} at {frame}");
                if let Some((mine, kept)) = fast {
                    assert_eq!((&mine, kept), (&s.mine, s.kept));
                    assert_eq!(crate::cardowns::cut(mine.into_iter(), a, b - a), crate::cardowns::cut(s.mine.into_iter(), a, b - a));
                }
            }
        }
    }

    /// A unit that left drops out of what its copy ever kept, the rest
    /// stays.
    #[test]
    fn what_left_is_no_longer_ever_kept() {
        // (Numbers no copy of another test has.)
        let (id, other) = (u64::MAX - 9, u64::MAX - 10);
        ever_add(0x10000, 0x50000, id);
        ever_add(0x10000, 0x50000, other);
        ever_remove(0x20000, 0x30000, id);
        assert_eq!(kept_parts(id, 0x0, 0x100000), vec![(0x10000, 0x20000), (0x30000, 0x50000)]);
        ever_remove(0x0, 0x18000, id);
        ever_remove(0x48000, 0x60000, id);
        assert_eq!(kept_parts(id, 0x0, 0x100000), vec![(0x18000, 0x20000), (0x30000, 0x48000)]);
        assert_eq!(kept_parts(other, 0x0, 0x100000), vec![(0x10000, 0x50000)]);
        ever_remove(0x0, 0x100000, id);
        assert!(kept_parts(id, 0x0, 0x100000).is_empty());
        ever_forget(other);
    }

    /// Whatever is set where, the stretches stay apart and in order, and
    /// each address is what was set there last.
    #[test]
    fn stretches_hold_what_was_set_last() {
        let mut runs = Runs::default();
        let mut truth = vec![0u8; 64];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let a = seed % 64;
            let b = (a + 1 + (seed >> 8) % 12).min(64);
            let what = ((seed >> 20) % 5) as u8;
            let kind = match what {
                0 => None,
                1 => Some(Kind::Kept(KeptBy::File)),
                2 => Some(Kind::Refused { until: 1 }),
                n => owned(u64::from(n)),
            };
            runs.set(a * 0x1000, b * 0x1000, kind);
            truth[a as usize..b as usize].fill(what);
            let mut end = 0;
            for (&from, run) in &runs.0 {
                assert!(from >= end && from < run.to);
                end = run.to;
            }
            for (i, &t) in truth.iter().enumerate() {
                let at = i as u64 * 0x1000;
                let found = runs.0.range(..=at).next_back().filter(|(_, r)| r.to > at).map(|(_, r)| match r.kind {
                    Kind::Kept(_) => 1u8,
                    Kind::Refused { .. } => 2,
                    Kind::Owned { id, .. } => id as u8,
                });
                assert_eq!(found.unwrap_or(0), t, "at {at:#x}");
            }
        }
    }
}
