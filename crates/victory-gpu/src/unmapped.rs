//! Windows of title memory outside buffers (`crate::shadow`'s table of
//! windows) over memory the title no longer maps: the old scene's at a scene
//! load. Run ab39-owns8 (`ram-status-hwrt.md` 1.2 and 3): the windows rose
//! from about 2.7 GB to 5.4 GB in 1,261 at the load (150-170 s), all of it
//! the PC's memory shared with the card, the windows of both scenes alive
//! together, and nothing let any of them go.
//!
//! The census ([`census_tick`]; with the ledger, `VICTORY_VRAM_LEDGER`, every
//! 5 s, when `VICTORY_SYNC_TELL_COUNT=1` or [`go_on`]; on a thread of its
//! own): of the windows alive, those wholly and those partly over memory that
//! is neither shown by a view the runtime told of (`crate::inplace`, the
//! runtime's table's pages among them) nor committed (Windows: freed,
//! decommitted, or a view unmapped down to its placeholder), by how long ago
//! a draw last asked for each; and the windows over mapped memory nobody
//! asked for in over 10 s, which tells what a rule by age alone would take.
//!
//! `VICTORY_WINDOWS_UNMAPPED_GO=1` (off by default, [`go_on`]): the runtime's
//! notices that title memory goes (`crate::watch::title_memory_unmapping`
//! for views, the pool's runs and single pages and the table's pages alike;
//! `crate::watch::title_memory_freed` for the title's own memory freed or
//! decommitted; a pool free, `XMemFreePhysicalPages`, changes no address: the
//! views of its pages are unmapped by those calls) are noted ([`noted`]). At
//! the next sweep ([`sweep`], once a second on `victory-later`) the windows
//! over what was noted that lie wholly over memory no longer mapped wait to
//! go, and each goes as soon as nothing but the table of windows holds it
//! (`crate::shadow::let_go_unmapped`: the rule of the idle sweep without its
//! age): no list, flight, pass or thread holds the copy, and no descriptor
//! slot (nor a thread's cache of made views) keeps its host buffer. One that
//! is held stays, as today, and is looked at again at each sweep (for two
//! minutes at most). A slot made later for that memory asks the table and
//! gets a window made anew by the path that makes every window.
//!
//! What a slot that still shows such a window does today: the slot keeps the
//! host buffer, and the window's refresh reads title memory through
//! `crate::host::copy_mapped`, which reads by the kernel and puts zeros where
//! nothing is mapped (the runtime's table's pages are read through the
//! table): no fault, the draw reads zeros. The rule never changes such a
//! window: it lets go only what no slot shows.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use crate::shadow::Going;

/// The unit title memory is mapped in.
const K64: u64 = 64 << 10;

/// Whether windows over memory no longer mapped go
/// (`VICTORY_WINDOWS_UNMAPPED_GO=1`; off by default).
pub(crate) fn go_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_WINDOWS_UNMAPPED_GO").is_ok_and(|v| v.trim() == "1"))
}

// ---------------------------------------------------------------------------
// Pure parts.

/// `ranges` in order, those that overlap or touch joined.
fn join(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|r| r.0 < r.1);
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// Of `[start, end)`, the bytes that neither `shown` (what views show, in
/// order, as `(address, bytes)`) holds nor `region` says are committed:
/// `region(at)` is whether the memory at `at` is committed and where the
/// memory of that state ends (past `at`).
fn unmapped_bytes(start: u64, end: u64, shown: &[(u64, u64)], mut region: impl FnMut(u64) -> (bool, u64)) -> u64 {
    let mut gone = 0;
    let mut gap = |from: u64, to: u64, gone: &mut u64| {
        let mut at = from;
        while at < to {
            let (committed, until) = region(at);
            let next = if until > at { until.min(to) } else { to };
            if !committed {
                *gone += next - at;
            }
            at = next;
        }
    };
    let mut at = start;
    for &(from, bytes) in shown {
        let (from, to) = (from.max(start), from.saturating_add(bytes).min(end));
        if from >= to {
            continue;
        }
        if from > at {
            gap(at, from, &mut gone);
        }
        at = at.max(to);
    }
    if at < end {
        gap(at, end, &mut gone);
    }
    gone
}

/// How a window lies over memory no longer mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lies {
    Mapped,
    Partly,
    Wholly,
}

fn lies(len: u64, unmapped: u64) -> Lies {
    if unmapped == 0 {
        Lies::Mapped
    } else if unmapped >= len {
        Lies::Wholly
    } else {
        Lies::Partly
    }
}

/// How long ago `used` was at `now` (both [`crate::host::moment`]s: frames in
/// the high half, tenths of a second in the low): 0 this frame (and under a
/// second), 1 under a second, 2 one to ten seconds, 3 over ten.
fn age(now: u64, used: u64) -> usize {
    let tenths = (now & 0xffff_ffff).saturating_sub(used & 0xffff_ffff);
    if now >> 32 <= used >> 32 && tenths < 10 {
        0
    } else if tenths < 10 {
        1
    } else if tenths <= 100 {
        2
    } else {
        3
    }
}

/// Windows let go by the rule, when (ms), for "made again within 10 s".
#[derive(Default)]
struct Gone {
    at: HashMap<(u64, u64), u64>,
}

impl Gone {
    /// The window of `key` went at `now`.
    fn went(&mut self, key: (u64, u64), now: u64) {
        self.at.insert(key, now);
    }

    /// The window of `key` is made at `now`: whether the rule let it go
    /// within the 10 s before.
    fn made(&mut self, key: (u64, u64), now: u64) -> bool {
        self.at.remove(&key).is_some_and(|went| now <= went + 10_000)
    }

    /// Those that went over 10 s ago are forgotten.
    fn prune(&mut self, now: u64) {
        self.at.retain(|_, went| now <= *went + 10_000);
    }
}

/// A window that waits to go: the copy's address (the one looked at; a
/// window made anew under the same key is another), since when (ms),
/// whether its holding was counted.
struct Waiting {
    id: usize,
    len: u64,
    since: u64,
    counted: bool,
}

/// How long a window waits to go before it is given up on (ms).
const WAIT_MOST: u64 = 120_000;
/// How many windows a sweep looks at anew (each a look at the views and at
/// most a few questions to Windows); those past it are not looked at for
/// that notice (they stay, as without the rule).
const LOOK_MOST: usize = 1024;
/// How long a notice waits before it is looked at (ms): it comes before the
/// runtime's change.
const SETTLE_MS: u64 = 100;

// ---------------------------------------------------------------------------
// What Windows says of memory.

/// Whether memory is committed, asked of Windows one region at a time, the
/// last answer kept (asked in address order, most windows share it).
#[derive(Default)]
struct Regions {
    last: Option<(u64, u64, bool)>,
}

impl Regions {
    fn at(&mut self, at: u64) -> (bool, u64) {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
        if let Some((from, to, committed)) = self.last
            && from <= at
            && at < to
        {
            return (committed, to);
        }
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size; any address may be asked.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        if n == 0 {
            // Not answered: taken as mapped (nothing goes for it).
            return (true, at + K64);
        }
        let (from, to) = (info.BaseAddress as u64, (info.BaseAddress as u64).saturating_add(info.RegionSize as u64));
        let committed = info.State == MEM_COMMIT;
        self.last = Some((from, to, committed));
        (committed, to.max(at + 1))
    }
}

/// Bytes of `[start, start + len)` no longer mapped: shown by no view the
/// runtime told of, and not committed.
fn unmapped_of(start: u64, len: u64, regions: &mut Regions) -> u64 {
    let shown: Vec<(u64, u64)> =
        crate::inplace::shown_runs(start as usize, len as usize).into_iter().map(|(at, n)| (at as u64, n as u64)).collect();
    unmapped_bytes(start, start + len, &shown, |at| regions.at(at))
}

// ---------------------------------------------------------------------------
// The rule (`VICTORY_WINDOWS_UNMAPPED_GO=1`).

/// Notices not yet looked at: from, to (0: the allocation at `from`, freed
/// whole), when (ms).
static NOTED: Mutex<Vec<(u64, u64, u64)>> = Mutex::new(Vec::new());
/// Windows that wait to go, by their own key.
static WAITING: Mutex<BTreeMap<(u64, u64), Waiting>> = Mutex::new(BTreeMap::new());
/// How many wait ([`WAITING`]'s length), for [`mapped_again`].
static WAITING_N: AtomicUsize = AtomicUsize::new(0);
/// The longest window that ever waited, for looking back far enough.
static WAITING_LONGEST: AtomicU64 = AtomicU64::new(0);
/// Windows the rule let go lately ([`Gone`]), and how many.
static GONE: std::sync::LazyLock<Mutex<Gone>> = std::sync::LazyLock::new(Default::default);
static GONE_N: AtomicUsize = AtomicUsize::new(0);

/// Since the last line: windows let go and bytes; made again within 10 s and
/// bytes; held when first looked at, by a list, flight, pass or thread (the
/// copy) and bytes, by a slot or a thread's cache of made views (its host
/// buffer) and bytes; given up on after [`WAIT_MOST`]; windows looked at anew,
/// of them found wholly over memory no longer mapped.
static COUNTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const C_GONE: usize = 0;
const C_AGAIN: usize = 2;
const C_HELD_COPY: usize = 4;
const C_HELD_SLOT: usize = 6;
const C_GIVEN_UP: usize = 8;
const C_LOOKED: usize = 9;
static FOUND: AtomicU64 = AtomicU64::new(0);

/// The runtime is about to unmap title memory `[at, at + len)`, or the title
/// frees or decommits memory of its own there (`len` 0: the whole allocation
/// at `at`). Noted for the next [`sweep`]; nothing without [`go_on`].
pub(crate) fn noted(at: usize, len: usize) {
    if !go_on() {
        return;
    }
    let now = crate::host::now_ms();
    let (at, end) = (at as u64, if len == 0 { 0 } else { at.saturating_add(len) as u64 });
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    // (Pages of the table come one after another: one notice for a run.)
    if let Some(last) = noted.last_mut()
        && end != 0
        && last.1 == at
    {
        last.1 = end;
        last.2 = now;
        return;
    }
    // (Without sweeps, `VICTORY_SWEEP=0`, nothing looks at them: the oldest
    // are dropped, and their windows stay, as without the rule.)
    if noted.len() >= 1 << 16 {
        noted.drain(..1 << 15);
    }
    noted.push((at, end, now));
}

/// The runtime mapped title memory `[at, at + len)`: the windows over it
/// that waited to go are over mapped memory again, and stay.
pub(crate) fn mapped_again(at: usize, len: usize) {
    if WAITING_N.load(Relaxed) == 0 {
        return;
    }
    let (at, end) = (at as u64, at.saturating_add(len) as u64);
    let reach = WAITING_LONGEST.load(Relaxed);
    let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
    let over: Vec<(u64, u64)> =
        waiting.range((at.saturating_sub(reach), 0)..(end, 0)).filter(|(key, _)| key.0 + key.1 > at).map(|(key, _)| *key).collect();
    for key in over {
        waiting.remove(&key);
    }
    WAITING_N.store(waiting.len(), Relaxed);
}

/// A window of `key` is being made (`crate::shadow`'s table of windows):
/// counted if the rule let it go within the 10 s before.
pub(crate) fn made(key: (u64, u64)) {
    if GONE_N.load(Relaxed) == 0 {
        return;
    }
    let mut gone = GONE.lock().unwrap_or_else(|e| e.into_inner());
    if gone.made(key, crate::host::now_ms()) {
        COUNTS[C_AGAIN].fetch_add(1, Relaxed);
        COUNTS[C_AGAIN + 1].fetch_add(key.1, Relaxed);
    }
    GONE_N.store(gone.at.len(), Relaxed);
}

/// Once a second, from the sweep: the notices looked at, the windows over
/// what they noted that lie wholly over memory no longer mapped made to
/// wait, and every window that waits let go if nothing but the table of
/// windows holds it. With [`go_on`] only.
pub(crate) fn sweep() {
    if !go_on() {
        return;
    }
    let now = crate::host::now_ms();
    let mut regions = Regions::default();
    // The notices old enough to look at; whole allocations freed run to the
    // end of the memory not committed from their start.
    let ripe: Vec<(u64, u64)> = {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let (ripe, young): (Vec<_>, Vec<_>) = noted.drain(..).partition(|n| n.2 + SETTLE_MS <= now);
        *noted = young;
        ripe.into_iter().map(|(from, to, _)| (from, to)).collect()
    };
    let ripe: Vec<(u64, u64)> = ripe
        .into_iter()
        .map(|(from, to)| {
            if to != 0 {
                return (from, to);
            }
            match regions.at(from) {
                (false, end) => (from, end),
                (true, _) => (from, from),
            }
        })
        .collect();
    let runs = join(ripe);
    if !runs.is_empty() {
        let over = crate::shadow::windows_over(&runs);
        // (Looked at with nothing held: the mapper's `mapped_again` takes
        // the table of those waiting.)
        let fresh: Vec<((u64, u64), usize)> = {
            let waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            over.into_iter().filter(|(key, id)| !waiting.get(key).is_some_and(|w| w.id == *id)).take(LOOK_MOST).collect()
        };
        COUNTS[C_LOOKED].fetch_add(fresh.len() as u64, Relaxed);
        let found: Vec<((u64, u64), usize)> =
            fresh.into_iter().filter(|&((start, len), _)| lies(len, unmapped_of(start, len, &mut regions)) == Lies::Wholly).collect();
        FOUND.fetch_add(found.len() as u64, Relaxed);
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        for (key, id) in found {
            WAITING_LONGEST.fetch_max(key.1, Relaxed);
            waiting.insert(key, Waiting { id, len: key.1, since: now, counted: false });
        }
        WAITING_N.store(waiting.len(), Relaxed);
    }
    let asked: Vec<((u64, u64), usize)> = {
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        let old: Vec<(u64, u64)> = waiting.iter().filter(|(_, w)| now >= w.since + WAIT_MOST).map(|(key, _)| *key).collect();
        COUNTS[C_GIVEN_UP].fetch_add(old.len() as u64, Relaxed);
        for key in old {
            waiting.remove(&key);
        }
        WAITING_N.store(waiting.len(), Relaxed);
        waiting.iter().map(|(key, w)| (*key, w.id)).collect()
    };
    if !asked.is_empty() {
        let answers = crate::shadow::let_go_unmapped(&asked);
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        let mut gone = GONE.lock().unwrap_or_else(|e| e.into_inner());
        for ((key, id), answer) in asked.into_iter().zip(answers) {
            match answer {
                Going::Gone(bytes) => {
                    COUNTS[C_GONE].fetch_add(1, Relaxed);
                    COUNTS[C_GONE + 1].fetch_add(bytes, Relaxed);
                    gone.went(key, now);
                    waiting.remove(&key);
                }
                Going::Absent => {
                    if waiting.get(&key).is_some_and(|w| w.id == id) {
                        waiting.remove(&key);
                    }
                }
                Going::HeldByCopy | Going::HeldBySlot => {
                    if let Some(w) = waiting.get_mut(&key)
                        && !w.counted
                    {
                        w.counted = true;
                        let at = if answer == Going::HeldByCopy { C_HELD_COPY } else { C_HELD_SLOT };
                        COUNTS[at].fetch_add(1, Relaxed);
                        COUNTS[at + 1].fetch_add(key.1, Relaxed);
                    }
                }
            }
        }
        GONE_N.store(gone.at.len(), Relaxed);
        WAITING_N.store(waiting.len(), Relaxed);
    }
    if GONE_N.load(Relaxed) > 0 {
        let mut gone = GONE.lock().unwrap_or_else(|e| e.into_inner());
        gone.prune(now);
        GONE_N.store(gone.at.len(), Relaxed);
    }
    line(now);
}

/// The rule's line, every 5 s while it is on.
fn line(now: u64) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let last = LAST.load(Relaxed);
    if now < last + 5_000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let c: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Relaxed)).collect();
    let found = FOUND.swap(0, Relaxed);
    let (waiting, bytes) = {
        let waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        (waiting.len(), waiting.values().map(|w| w.len).sum::<u64>())
    };
    let mb = |b: u64| b >> 20;
    tracing::info!(
        "windows over title memory no longer mapped (VICTORY_WINDOWS_UNMAPPED_GO=1), since the last line: let go {} {} MB; made again \
         within 10 s of going {} {} MB; held when first found (they stay and are looked at again each second): by a list, flight, pass \
         or thread {} {} MB, by a descriptor slot or a thread's cache of made views {} {} MB; given up on after {} s {}; looked at anew {}, \
         {} of them wholly over memory no longer mapped; waiting to go now {} {} MB",
        c[C_GONE],
        mb(c[C_GONE + 1]),
        c[C_AGAIN],
        mb(c[C_AGAIN + 1]),
        c[C_HELD_COPY],
        mb(c[C_HELD_COPY + 1]),
        c[C_HELD_SLOT],
        mb(c[C_HELD_SLOT + 1]),
        WAIT_MOST / 1000,
        c[C_GIVEN_UP],
        c[C_LOOKED],
        found,
        waiting,
        mb(bytes),
    );
}

// ---------------------------------------------------------------------------
// The census.

/// What the census counts: windows alive (count, bytes); of them wholly and
/// partly over memory no longer mapped, by [`age`] (count, bytes each); of
/// the wholly, those nothing but the table holds (count, bytes); windows over
/// mapped memory unused for over 10 s (count, bytes); of the partly, the
/// bytes that lie over memory no longer mapped (what cutting them to their
/// mapped stretches would give back at most: `ram-peak-r12.md` 4).
#[derive(Default, Debug, PartialEq, Eq)]
struct Tally {
    alive: [u64; 2],
    wholly: [[u64; 2]; 4],
    partly: [[u64; 2]; 4],
    wholly_alone: [u64; 2],
    mapped_idle: [u64; 2],
    partly_unmapped: u64,
}

impl Tally {
    /// A window of `len` bytes, `unmapped` of them over memory no longer
    /// mapped.
    fn add(&mut self, len: u64, unmapped: u64, age: usize, alone: bool) {
        let lies = lies(len, unmapped);
        if lies == Lies::Partly {
            self.partly_unmapped += unmapped;
        }
        let add = |pair: &mut [u64; 2]| {
            pair[0] += 1;
            pair[1] += len;
        };
        add(&mut self.alive);
        match lies {
            Lies::Wholly => {
                add(&mut self.wholly[age]);
                if alone {
                    add(&mut self.wholly_alone);
                }
            }
            Lies::Partly => add(&mut self.partly[age]),
            Lies::Mapped if age == 3 => add(&mut self.mapped_idle),
            Lies::Mapped => {}
        }
    }
}

/// Whether a census runs now.
static CENSUS: AtomicBool = AtomicBool::new(false);

/// From the ledger's lines, every 5 s: a census on a thread of its own (it
/// asks the views and Windows of every window), which says its line when
/// done; with `VICTORY_SYNC_TELL_COUNT=1` or [`go_on`] only, one at a time.
pub(crate) fn census_tick() {
    if !(crate::synctell::counting() || go_on()) || CENSUS.swap(true, Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new().name("victory-unmapped".into()).spawn(|| {
        let began = std::time::Instant::now();
        let tally = census();
        say(&tally, began.elapsed());
        CENSUS.store(false, Relaxed);
    });
    if spawned.is_err() {
        CENSUS.store(false, Relaxed);
    }
}

fn census() -> Tally {
    let looks = crate::shadow::windows_looked();
    let now = crate::host::moment();
    let mut regions = Regions::default();
    let mut tally = Tally::default();
    for w in looks {
        // (In place, `crate::inplace`: no copy of its own.)
        if w.placed {
            continue;
        }
        let unmapped = unmapped_of(w.start, w.len, &mut regions);
        tally.add(w.len, unmapped, age(now, w.used), w.alone);
    }
    tally
}

fn say(t: &Tally, took: std::time::Duration) {
    let mb = |b: u64| b >> 20;
    let ages = |a: &[[u64; 2]; 4]| {
        format!(
            "{} {} MB this frame, {} {} MB under 1 s ago, {} {} MB 1-10 s, {} {} MB over 10 s",
            a[0][0],
            mb(a[0][1]),
            a[1][0],
            mb(a[1][1]),
            a[2][0],
            mb(a[2][1]),
            a[3][0],
            mb(a[3][1])
        )
    };
    let sum = |a: &[[u64; 2]; 4]| a.iter().fold([0, 0], |s, p| [s[0] + p[0], s[1] + p[1]]);
    let (wholly, partly) = (sum(&t.wholly), sum(&t.partly));
    tracing::info!(
        "windows of title memory outside buffers over memory no longer mapped (shown by no view the runtime told of and not committed: \
         freed, decommitted or unmapped; census every 5 s with VICTORY_SYNC_TELL_COUNT=1 or VICTORY_WINDOWS_UNMAPPED_GO=1, in place not \
         counted): alive {} {} MB; wholly over it {} {} MB (last asked for by a draw: {}), of them held by nothing but the table of windows \
         {} {} MB; partly {} {} MB ({}), unmapped bytes inside them {} MB; over mapped memory but not asked for in over 10 s {} \
         {} MB; the census took {} ms",
        t.alive[0],
        mb(t.alive[1]),
        wholly[0],
        mb(wholly[1]),
        ages(&t.wholly),
        t.wholly_alone[0],
        mb(t.wholly_alone[1]),
        partly[0],
        mb(partly[1]),
        ages(&t.partly),
        mb(t.partly_unmapped),
        t.mapped_idle[0],
        mb(t.mapped_idle[1]),
        took.as_millis(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_that_touch_or_overlap_are_one() {
        assert_eq!(join(vec![(30, 40), (0, 10), (10, 20), (35, 50), (60, 60), (70, 80)]), vec![(0, 20), (30, 50), (70, 80)]);
        assert_eq!(join(Vec::new()), Vec::new());
    }

    /// What views show is mapped; of the rest, what is not committed is not.
    #[test]
    fn unmapped_is_what_no_view_shows_and_is_not_committed() {
        let k = K64;
        // Committed below 4k, reserved from 4k to 8k, committed from 8k.
        let region = |at: u64| if at < 4 * k { (true, 4 * k) } else if at < 8 * k { (false, 8 * k) } else { (true, u64::MAX) };
        assert_eq!(unmapped_bytes(0, 10 * k, &[], region), 4 * k);
        // A view over 5k..7k: shown, so mapped.
        assert_eq!(unmapped_bytes(0, 10 * k, &[(5 * k, 2 * k)], region), 2 * k);
        // Views over all of the reserved part, one reaching outside.
        assert_eq!(unmapped_bytes(4 * k, 4 * k, &[(3 * k, 3 * k), (6 * k, 2 * k)], region), 0);
        assert_eq!(unmapped_bytes(4 * k, 8 * k, &[(3 * k, 3 * k), (6 * k, 2 * k)], region), 0);
        // Wholly over the reserved part.
        assert_eq!(unmapped_bytes(4 * k + 10, 6 * k, &[], region), 2 * k - 10);
        // A region with no answer past its start does not loop.
        assert_eq!(unmapped_bytes(0, 3 * k, &[], |at| (false, at)), 3 * k);
    }

    #[test]
    fn a_window_lies_over_mapped_memory_partly_or_wholly() {
        assert_eq!(lies(100, 0), Lies::Mapped);
        assert_eq!(lies(100, 1), Lies::Partly);
        assert_eq!(lies(100, 100), Lies::Wholly);
    }

    #[test]
    fn ages_are_this_frame_a_second_ten_seconds_or_more() {
        let at = |frame: u64, tenths: u64| (frame << 32) | tenths;
        assert_eq!(age(at(5, 100), at(5, 95)), 0);
        assert_eq!(age(at(6, 100), at(5, 95)), 1);
        // The same frame but long ago (a title that waits for no frames).
        assert_eq!(age(at(5, 200), at(5, 95)), 3);
        assert_eq!(age(at(9, 150), at(5, 100)), 2);
        assert_eq!(age(at(9, 200), at(5, 100)), 2);
        assert_eq!(age(at(9, 201), at(5, 100)), 3);
    }

    #[test]
    fn the_census_counts_by_how_and_how_long_ago() {
        let mut t = Tally::default();
        t.add(4, 4, 3, true);
        t.add(4, 9, 0, false);
        t.add(2, 1, 2, true);
        t.add(6, 5, 1, false);
        t.add(8, 0, 3, true);
        t.add(8, 0, 1, true);
        assert_eq!(t.alive, [6, 32]);
        assert_eq!(t.wholly, [[1, 4], [0, 0], [0, 0], [1, 4]]);
        assert_eq!(t.wholly_alone, [1, 4]);
        assert_eq!(t.partly, [[0, 0], [1, 6], [1, 2], [0, 0]]);
        assert_eq!(t.mapped_idle, [1, 8]);
        // The partly unmapped windows' bytes over memory no longer mapped.
        assert_eq!(t.partly_unmapped, 6);
    }

    #[test]
    fn a_window_made_again_counts_within_ten_seconds_once() {
        let mut g = Gone::default();
        g.went((1, 4), 1_000);
        g.went((2, 4), 1_000);
        assert!(g.made((1, 4), 11_000));
        assert!(!g.made((1, 4), 11_000), "once");
        assert!(!g.made((2, 4), 11_001), "too late");
        assert!(!g.made((3, 4), 2_000), "never let go");
        g.went((5, 4), 1_000);
        g.prune(11_001);
        assert!(g.at.is_empty());
    }

    /// Memory of the test's own, reserved, committed in part: what Windows
    /// says of it ([`Regions`]).
    #[test]
    fn regions_say_what_is_committed() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: an allocation of the test's own.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), 8 * K64 as usize, MEM_RESERVE, PAGE_NOACCESS) as u64;
            assert_ne!(base, 0);
            VirtualAlloc((base + 2 * K64) as *const _, 2 * K64 as usize, MEM_COMMIT, PAGE_READWRITE);
            let mut regions = Regions::default();
            assert_eq!(unmapped_bytes(base, base + 8 * K64, &[], |at| regions.at(at)), 6 * K64);
            assert_eq!(unmapped_bytes(base + 2 * K64, base + 4 * K64, &[], |at| regions.at(at)), 0);
            VirtualFree(base as *mut _, 0, MEM_RELEASE);
        }
    }
}
