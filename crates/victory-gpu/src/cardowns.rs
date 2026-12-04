//! Title memory whose shader writes stay on the card (`VICTORY_CARD_OWNS`;
//! off by default): the second stage of "shader-written ranges belong to the
//! card" (`D:\victory-runs\research\cpu-missing-fable.md`, change 1).
//!
//! Today every range a list declares as written by its shaders is
//! snapshotted (or hashed on the card), compared after the submission, and
//! what changed is fetched and merged into title memory (`crate::land`); the
//! next refresh reads those landed bytes again (the landing echo). For memory
//! the title's CPU never reads that is all work for nothing: the 90 MiB
//! buffer at `0xd6b610000` (written by a compute pass every frame, declared
//! "written by shaders" by the title's own pass callback, `+0x360a0`,
//! `docs\title-patch-candidates.md`) was 31 of 52 MB fetched a frame in the
//! coffee shop and most of the echo.
//!
//! Here a fixed list of title ranges is not declared written where it lies in
//! a host copy in the card's memory ([`cut`], `Shadow::gpu_writes`, and the
//! picked views of `crate::picked`): not snapshotted, compared, fetched or
//! landed. The card's copy is the truth for those bytes; title memory keeps
//! what it had. What the title's CPU writes there still goes up, the dwords it
//! changed only (`Shadow::keep_stores`): the write wins for those bytes.
//!
//! `VICTORY_CARD_OWNS=<title address>+<bytes>[,...]`, or a preset by name
//! ([`PRESETS`]: `pass`, the buffers the pass callback declares written by
//! shaders alone whose address is known). Numbers are hex with `0x`, or
//! decimal. With the diagnostics build `VICTORY_AB=<s>,VICTORY_CARD_OWNS`
//! turns the list on and off by phases (the list itself still comes from
//! `VICTORY_CARD_OWNS`).
//!
//! The safety net. The title's pages of a listed range get a read guard
//! (`crate::landreads`; `VICTORY_CARD_OWNS_GUARD=0`: none): a CPU read of
//! them is told loudly (address, thread, how often). With
//! `VICTORY_CARD_OWNS_DROP=1` such a read (or a step of ours on the CPU that
//! reads a listed range) takes the range off the list for the rest of the run
//! and gives it back ([`give_back`]): the next submission declares it written
//! whole and fetches every piece of it (no compare), and the submissions of
//! the next few frames declare it as any written range, so that what lists
//! translated before the change wrote lands too. The read that was seen got
//! the old bytes: that cannot be helped without fetching inside the fault.
//! The same give-back follows the A/B switch going off.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::shadow::Shadow;

/// Named lists: the buffers the title's pass callback declares written by
/// shaders alone (state 5) whose address is known from the logs of this
/// title: the 90 MiB buffer (4-byte elements, the size of the settings'
/// level 2; level 0 makes it 45 MB, level 3 120 MB, and then it is not this
/// range: say it by address and size). Its sibling of 36-byte records has no
/// address in the logs yet.
pub(crate) const PRESETS: &[(&str, &[(u64, u64)])] = &[("pass", &[(0xd_6b61_0000, 0x5a0_0000)])];

/// The highest title address a range may reach.
const ADDRESS_END: u64 = 1 << 48;

/// Parses a list: entries `<address>+<bytes>` or preset names, separated by
/// commas, semicolons or spaces. The ranges (from, to), in order, those that
/// overlap or touch joined; and the entries that could not be read.
pub(crate) fn parse(text: &str) -> (Vec<(u64, u64)>, Vec<String>) {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut bad: Vec<String> = Vec::new();
    for entry in text.split([',', ';', ' ', '\t']).map(str::trim).filter(|e| !e.is_empty()) {
        if let Some((_, preset)) = PRESETS.iter().find(|(name, _)| name.eq_ignore_ascii_case(entry)) {
            ranges.extend(preset.iter().map(|&(at, len)| (at, at + len)));
            continue;
        }
        let range = entry.split_once('+').and_then(|(at, len)| {
            let (at, len) = (number(at)?, number(len)?);
            let to = at.checked_add(len)?;
            (len > 0 && to <= ADDRESS_END).then_some((at, to))
        });
        match range {
            Some(range) => ranges.push(range),
            None => bad.push(entry.to_string()),
        }
    }
    ranges.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match joined.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => joined.push((from, to)),
        }
    }
    (joined, bad)
}

/// A number: hex with `0x`, else decimal.
pub(crate) fn number(text: &str) -> Option<u64> {
    let text = text.trim().replace('_', "");
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// Of a declared write `[at, at + len)`, what lies outside `listed` (ranges
/// from, to; in order, apart): the parts still to declare (address,
/// bytes), and the bytes left on the card. `None` if no listed range meets
/// it: declared as it is.
pub(crate) fn cut(listed: impl Iterator<Item = (u64, u64)> + Clone, at: u64, len: u64) -> Option<(Vec<(u64, u64)>, u64)> {
    let end = at.saturating_add(len);
    if len == 0 || !listed.clone().any(|(from, to)| from < end && at < to) {
        return None;
    }
    let mut kept: Vec<(u64, u64)> = Vec::new();
    let mut left = 0;
    let mut here = at;
    for (from, to) in listed {
        if to <= here || from >= end {
            continue;
        }
        if from > here {
            kept.push((here, from - here));
        }
        let (a, b) = (from.max(here), to.min(end));
        left += b - a;
        here = b;
        if here >= end {
            break;
        }
    }
    if here < end {
        kept.push((here, end - here));
    }
    Some((kept, left))
}

/// A range of the list.
struct Entry {
    from: u64,
    to: u64,
    /// Taken off the list for the rest of the run ([`drop_range`]).
    dropped: AtomicBool,
    /// Whether its pages have the read guard now.
    guarded: AtomicBool,
}

struct List {
    entries: Vec<Entry>,
    text: String,
}

fn list() -> Option<&'static List> {
    static LIST: OnceLock<Option<List>> = OnceLock::new();
    LIST.get_or_init(|| {
        let text = std::env::var("VICTORY_CARD_OWNS").ok().filter(|t| !t.trim().is_empty() && t.trim() != "0")?;
        let (ranges, bad) = parse(&text);
        for entry in &bad {
            tracing::warn!("VICTORY_CARD_OWNS: '{entry}' is neither <address>+<bytes> nor a preset ({}): left out", preset_names());
        }
        if ranges.is_empty() {
            return None;
        }
        let said: Vec<String> = ranges.iter().map(|&(a, b)| format!("{a:#x}+{:#x}", b - a)).collect();
        tracing::info!(
            "shader writes left on the card for these title ranges in copies in the card's memory (VICTORY_CARD_OWNS={text}): {}; \
             read guard {} (VICTORY_CARD_OWNS_GUARD), taken off the list at a CPU read: {} (VICTORY_CARD_OWNS_DROP)",
            said.join(", "),
            if guard_on() { "on" } else { "off" },
            if drop_on() { "yes" } else { "no" },
        );
        let entries = ranges
            .into_iter()
            .map(|(from, to)| Entry { from, to, dropped: AtomicBool::new(false), guarded: AtomicBool::new(false) })
            .collect();
        Some(List { entries, text })
    })
    .as_ref()
}

fn preset_names() -> String {
    PRESETS.iter().map(|p| p.0).collect::<Vec<_>>().join(", ")
}

/// Whether the list is in force now: given, and (diagnostics, with
/// `VICTORY_AB=<s>,VICTORY_CARD_OWNS`) its phase on.
pub(crate) fn on() -> bool {
    if list().is_none() {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_CARD_OWNS") {
        return on;
    }
    true
}

/// Whether the listed ranges get the read guard (`VICTORY_CARD_OWNS_GUARD=0`:
/// not). Needs the copies of our own (`crate::safecopy`): a read of ours
/// through the kernel would fail on a guarded page.
fn guard_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_OWNS_GUARD").is_none_or(|v| v != "0") && crate::safecopy::on())
}

/// Whether a CPU read of a listed range takes it off the list
/// (`VICTORY_CARD_OWNS_DROP=1`; off by default: told only).
fn drop_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_OWNS_DROP").is_some_and(|v| v == "1"))
}

/// The ranges in force (from, to), in order.
fn listed() -> impl Iterator<Item = (u64, u64)> + Clone {
    list().into_iter().flat_map(|l| l.entries.iter()).filter(|e| !e.dropped.load(Relaxed)).map(|e| (e.from, e.to))
}

/// [`cut`] against the ranges in force, of a declared write to a copy in the
/// card's memory; `None` with the list not in force.
pub(crate) fn cut_declared(at: u64, len: u64) -> Option<(Vec<(u64, u64)>, u64)> {
    if !on() {
        return None;
    }
    cut(listed(), at, len)
}

/// Since the last line: declarations left on the card (new to their list),
/// and their bytes; ranges given back; steps of ours on the CPU that read a
/// listed range; reads of a listed range told.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const DECLS: usize = 0;
const BYTES: usize = 1;
const GIVEN: usize = 2;
const STEPS: usize = 3;
const READS: usize = 4;

/// A declaration of `bytes` was left on the card (counted once per list
/// and range).
pub(crate) fn left(bytes: u64) {
    COUNTS[DECLS].fetch_add(1, Relaxed);
    COUNTS[BYTES].fetch_add(bytes, Relaxed);
}

/// The copies in the card's memory a listed range was left in.
static COPIES: Mutex<Vec<(Weak<Shadow>, u64, u64)>> = Mutex::new(Vec::new());

/// `copy` has a listed range left on the card for the first time.
pub(crate) fn copy_seen(copy: &Arc<Shadow>) {
    let (start, len) = copy.span();
    let mut copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    copies.retain(|c| c.0.strong_count() > 0);
    copies.push((Arc::downgrade(copy), start, start + len));
    let over: Vec<String> = listed()
        .filter(|&(from, to)| from < start + len && start < to)
        .map(|(from, to)| format!("{from:#x}+{:#x}", to - from))
        .collect();
    let others = copies.iter().filter(|c| c.1 < start + len && start < c.2).count() - 1;
    tracing::info!(
        "a copy in the card's memory keeps shaders' writes to a listed range (VICTORY_CARD_OWNS): {start:#x}+{len:#x} ({}), \
         over {}{}",
        copy.kind_name(),
        over.join(", "),
        if others > 0 { format!("; {others} other copies of ours lie over it too: what one keeps the others do not see") } else { String::new() },
    );
}

/// What is to be given back, per copy: the title range, from which frame
/// on, and whether the whole has been asked for (fetched without a compare).
struct Back {
    copy: Weak<Shadow>,
    from: u64,
    to: u64,
    until: u64,
    whole_asked: bool,
}

static BACK: Mutex<Vec<Back>> = Mutex::new(Vec::new());

/// How many frames after a give-back its range is declared with every
/// submission: lists translated before are submitted that much later at most.
const BACK_FRAMES: u64 = 3;

/// `[from, to)` (title addresses) is the title's memory again: what the card
/// holds of it is to come back.
fn give_back_range(from: u64, to: u64) {
    let until = crate::frame::current() + BACK_FRAMES;
    let copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let mut back = BACK.lock().unwrap_or_else(|e| e.into_inner());
    for (copy, start, end) in copies.iter() {
        let (a, b) = (from.max(*start), to.min(*end));
        if a < b && copy.strong_count() > 0 {
            back.push(Back { copy: copy.clone(), from: a, to: b, until, whole_asked: false });
            COUNTS[GIVEN].fetch_add(1, Relaxed);
        }
    }
}

/// Of a submission, after its refreshes: ranges given back (copy, title
/// address, bytes), each with whether it is fetched whole (the first
/// submission after the give-back) or declared as any written range.
pub(crate) fn give_back() -> Vec<(Arc<Shadow>, usize, usize, bool)> {
    if list().is_none() {
        return Vec::new();
    }
    let mut back = BACK.lock().unwrap_or_else(|e| e.into_inner());
    if back.is_empty() {
        return Vec::new();
    }
    let frame = crate::frame::current();
    let mut out = Vec::new();
    back.retain_mut(|b| {
        let Some(copy) = b.copy.upgrade() else {
            return false;
        };
        if b.whole_asked && frame > b.until {
            return false;
        }
        // (A range on the list again, with the switch on again: it is the
        // card's from here on.)
        if on() && cut(listed(), b.from, b.to - b.from).is_some_and(|(kept, _)| kept.is_empty()) {
            return false;
        }
        if copy.carded() {
            out.push((copy, b.from as usize, (b.to - b.from) as usize, !b.whole_asked));
        }
        b.whole_asked = true;
        true
    });
    out
}

/// Takes `entry` off the list for the rest of the run and gives it back.
fn drop_range(entry: &Entry, why: &str) {
    if entry.dropped.swap(true, Relaxed) {
        return;
    }
    tracing::warn!(
        "a listed range is taken off VICTORY_CARD_OWNS for the rest of the run ({why}): {:#x}+{:#x}; what the card holds of it \
         is fetched whole with the next submission and put into title memory",
        entry.from,
        entry.to - entry.from
    );
    if entry.guarded.swap(false, Relaxed) {
        crate::landreads::unguard_range(entry.from as usize, entry.to as usize);
    }
    give_back_range(entry.from, entry.to);
}

/// The entry holding title address `at`.
fn entry_at(at: u64) -> Option<&'static Entry> {
    list()?.entries.iter().find(|e| e.from <= at && at < e.to)
}

/// Steps of ours done on the CPU for a submission read `[at, at + len)` of
/// title memory (`what` they are): told if that is a listed range (the bytes
/// read are old: the card has the newer), and with
/// `VICTORY_CARD_OWNS_DROP=1` the range is taken off the list.
pub(crate) fn step_reads(what: &'static str, at: usize, len: usize) {
    let (at, end) = (at as u64, (at + len) as u64);
    let Some((from, to)) = listed().find(|&(from, to)| from < end && at < to) else {
        return;
    };
    COUNTS[STEPS].fetch_add(1, Relaxed);
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Relaxed) < 24 {
        tracing::warn!(
            "a step of ours on the CPU reads title memory the card owns (VICTORY_CARD_OWNS): {what} reads {at:#x}+{len:#x} in \
             {from:#x}+{:#x}: it gets the bytes title memory had, not what shaders wrote since",
            to - from
        );
    }
    if drop_on()
        && let Some(entry) = entry_at(from)
    {
        drop_range(entry, what);
    }
}

/// Reads of a listed range, as the guard saw them, by who and where.
#[derive(Default)]
struct Seen {
    /// (page, thread, instruction, who): times.
    sites: std::collections::BTreeMap<(usize, u32, usize, u8), u64>,
    writes: u64,
    refreshes: u64,
    ours: u64,
}

static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

/// The guard of the listed ranges saw these touches (`crate::landreads`).
pub(crate) fn touched(events: &[crate::landreads::Event]) {
    use crate::landreads::Who;
    if events.is_empty() {
        return;
    }
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Seen::default);
    for e in events {
        match (e.who, e.write) {
            (Who::Refresh | Who::Landing, _) => seen.refreshes += 1,
            (_, true) => seen.writes += 1,
            // Code of ours not marked (an early copy, a copy of another
            // host copy): told, not taken for the title's. Steps of ours
            // that read it are told by [`step_reads`].
            (Who::Ours, false) => {
                seen.ours += 1;
                let n = seen.sites.entry((e.page, e.tid, e.rip, Who::Ours as u8)).or_default();
                *n += 1;
                if *n == 1 && seen.sites.len() <= 8 {
                    tracing::info!(
                        "code of ours read title memory the card owns (VICTORY_CARD_OWNS): page {:#x}, thread {} ({}), instruction {}",
                        e.page,
                        e.tid,
                        crate::landreads::thread_name(e.tid),
                        crate::landreads::place(e.rip),
                    );
                }
            }
            (who, false) => {
                COUNTS[READS].fetch_add(1, Relaxed);
                let n = seen.sites.entry((e.page, e.tid, e.rip, who as u8)).or_default();
                *n += 1;
                if *n == 1 && seen.sites.len() <= 32 {
                    tracing::warn!(
                        "the CPU read title memory the card owns (VICTORY_CARD_OWNS): page {:#x}, {}, thread {} ({}), instruction {}",
                        e.page,
                        who.name(),
                        e.tid,
                        crate::landreads::thread_name(e.tid),
                        crate::landreads::place(e.rip),
                    );
                }
                if drop_on()
                    && let Some(entry) = entry_at(e.page as u64)
                {
                    drop_range(entry, "the CPU read it");
                }
            }
        }
    }
}

/// Once a frame (the title's present): the A/B switch's change, the guards,
/// what the guard saw (`events`: the touches of guarded ranges,
/// `crate::landreads::frame`).
pub(crate) fn frame(events: &[crate::landreads::Event]) {
    let Some(list) = list() else {
        return;
    };
    // (Those of this list's ranges: `crate::cardall` guards ranges too.)
    let events: Vec<crate::landreads::Event> = events.iter().filter(|e| entry_at(e.page as u64).is_some()).copied().collect();
    touched(&events);
    let now = on();
    // (0: not known yet, 1: off, 2: on.)
    static WAS: AtomicU8 = AtomicU8::new(0);
    let was = WAS.swap(1 + u8::from(now), Relaxed);
    if was == 2 && !now {
        tracing::info!("VICTORY_CARD_OWNS off for this phase: the listed ranges are given back");
        for e in list.entries.iter().filter(|e| !e.dropped.load(Relaxed)) {
            if e.guarded.swap(false, Relaxed) {
                crate::landreads::unguard_range(e.from as usize, e.to as usize);
            }
            give_back_range(e.from, e.to);
        }
    }
    if !now || !guard_on() {
        return;
    }
    // The guard goes on a range once a copy keeps it on the card (before,
    // the landings write it as before), on the parts in copies whose memory
    // the kernel watches (the guards' own memory is left alone).
    let copies: Vec<(u64, u64)> = COPIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|c| c.0.upgrade().filter(|s| s.kernel_watched()).map(|_| (c.1, c.2)))
        .collect();
    for e in list.entries.iter().filter(|e| !e.dropped.load(Relaxed) && !e.guarded.load(Relaxed)) {
        let parts: Vec<(usize, usize)> = copies
            .iter()
            .map(|&(start, end)| (e.from.max(start), e.to.min(end)))
            .filter(|(a, b)| a < b)
            .map(|(a, b)| (a as usize, b as usize))
            .collect();
        if parts.is_empty() {
            continue;
        }
        e.guarded.store(true, Relaxed);
        for (a, b) in parts {
            crate::landreads::guard_range(a, b);
        }
    }
}

/// Lines once in about 5 s (the frame-rate line's `frames` each second).
pub(crate) fn log(frames: f64) {
    let Some(list) = list() else {
        return;
    };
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
    let c: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let in_force = list.entries.iter().filter(|e| !e.dropped.load(Relaxed)).count();
    let copies = COPIES.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|c| c.0.strong_count() > 0).count();
    let (guarded, faults) = crate::landreads::guarded_stats();
    let (sites, writes, refreshes, ours) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = seen.take().unwrap_or_default();
        let mut by: Vec<((usize, u32, usize, u8), u64)> = seen.sites.into_iter().collect();
        by.sort_unstable_by_key(|s| std::cmp::Reverse(s.1));
        let sites: Vec<String> = by
            .iter()
            .take(6)
            .map(|((page, tid, rip, who), n)| {
                format!(
                    "{page:#x} {n}x by {} on thread {tid} ({}) at {}",
                    crate::landreads::Who::from_u8(*who).map_or("?", |w| w.name()),
                    crate::landreads::thread_name(*tid),
                    crate::landreads::place(*rip)
                )
            })
            .collect();
        (sites, seen.writes, seen.refreshes, seen.ours)
    };
    tracing::info!(
        "card-owned ranges, per frame (VICTORY_CARD_OWNS={}, in force now: {}): {in_force} of {} ranges on the list, kept in {copies} \
         copies in the card's memory; {:.1} declarations left on the card, {:.1} MB a frame not compared, fetched or landed \
         (declared bytes, each list once); {:.2} ranges given back; read guard on {guarded} pages, {faults} guard faults since the \
         last line; CPU reads seen {:.2} a frame{}, CPU writes {writes}, refreshes and landings of ours {refreshes}, other reads \
         by code of ours {ours}; steps of ours on the CPU reading them {:.2} a frame",
        list.text,
        if on() { "yes" } else { "no" },
        list.entries.len(),
        c[DECLS],
        c[BYTES] / (1 << 20) as f64,
        c[GIVEN],
        c[READS],
        if sites.is_empty() { String::new() } else { format!(" ({})", sites.join("; ")) },
        c[STEPS],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_read_with_presets_numbers_and_joins() {
        let (r, bad) = parse("0xd6b610000+0x5a00000");
        assert_eq!(r, vec![(0xd6b610000, 0xd6b610000 + 0x5a00000)]);
        assert!(bad.is_empty());
        let (r, _) = parse("pass");
        assert_eq!(r, vec![(0xd6b610000, 0xd71010000)]);
        assert_eq!(parse("PASS").0, r);
        // Decimal, several separators, overlap and touch joined, order kept.
        let (r, bad) = parse("4096+4096; 0x1000+0x10, 8192+16 0x10000+0x10");
        assert_eq!(r, vec![(0x1000, 0x2010), (0x10000, 0x10010)]);
        assert!(bad.is_empty());
        // What cannot be read is said and left out.
        let (r, bad) = parse("0x1000+0, nonsense, 0x1000, 0xffffffffffffffff+0x10, 0x2000+0x10");
        assert_eq!(r, vec![(0x2000, 0x2010)]);
        assert_eq!(bad, vec!["0x1000+0", "nonsense", "0x1000", "0xffffffffffffffff+0x10"]);
        assert_eq!(parse("  ").0, vec![]);
        assert_eq!(number("0x_1000"), Some(0x1000));
        assert_eq!(number("12"), Some(12));
        assert_eq!(number("0xg"), None);
    }

    #[test]
    fn a_listed_range_is_left_out_of_what_is_declared() {
        let listed = [(0x1000u64, 0x2000u64), (0x3000, 0x4000)];
        let it = || listed.iter().copied();
        // Nothing listed in it: declared as it is.
        assert_eq!(cut(it(), 0x0, 0x1000), None);
        assert_eq!(cut(it(), 0x2000, 0x1000), None);
        assert_eq!(cut(it(), 0x5000, 0x10), None);
        assert_eq!(cut(it(), 0x1000, 0), None);
        // All of it listed: nothing declared.
        assert_eq!(cut(it(), 0x1000, 0x1000), Some((vec![], 0x1000)));
        assert_eq!(cut(it(), 0x1800, 0x10), Some((vec![], 0x10)));
        // Partly: the rest declared, each part once, in order.
        assert_eq!(cut(it(), 0x800, 0x1000), Some((vec![(0x800, 0x800)], 0x800)));
        assert_eq!(cut(it(), 0x1800, 0x1000), Some((vec![(0x2000, 0x800)], 0x800)));
        assert_eq!(cut(it(), 0x0, 0x5000), Some((vec![(0x0, 0x1000), (0x2000, 0x1000), (0x4000, 0x1000)], 0x2000)));
        assert_eq!(cut(it(), 0x1800, 0x2000), Some((vec![(0x2000, 0x1000)], 0x1000)));
        // An empty list leaves everything as it is.
        assert_eq!(cut(std::iter::empty(), 0x1000, 0x1000), None);
    }

    #[test]
    fn what_is_left_and_kept_adds_up() {
        let listed = [(0x1000u64, 0x1100u64), (0x1200, 0x1300), (0x5000, 0x9000)];
        for at in (0..0xa000u64).step_by(0x180) {
            for len in [1u64, 0x80, 0x100, 0x333, 0x1000, 0x4000] {
                let (kept, left) = cut(listed.iter().copied(), at, len).unwrap_or((vec![(at, len)], 0));
                assert_eq!(kept.iter().map(|k| k.1).sum::<u64>() + left, len, "{at:#x}+{len:#x}");
                for &(a, n) in &kept {
                    assert!(n > 0 && a >= at && a + n <= at + len);
                    assert!(listed.iter().all(|&(f, t)| a + n <= f || a >= t), "{a:#x}+{n:#x} is listed");
                }
                assert!(kept.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0));
            }
        }
    }
}
