//! Free pages of the title's page pool, counted, and given back to Windows
//! (`VICTORY_POOL_GIVE_BACK`; research: ram-title-pages.md section 3).
//!
//! The pool is one pagefile-backed section (`XMemAllocatePhysicalPages`, 6.2
//! GB). Its RAM sits in our own view of the whole section
//! ([`super::Section::window`]): DirectStorage writes through it. A page the
//! title shows at no address outside the pool's own range is free; the
//! title's allocator hands it out again later. Its bytes stay in RAM until
//! Windows trims them, and then they are compressed or written to the page
//! file, for a page whose bytes nobody wants.
//!
//! Section pages cannot be decommitted. `VirtualAlloc(MEM_RESET)` is allowed
//! on a view of a section backed by the page file ("A shared view is only
//! acceptable if it is mapped to a paging file"): the page is no longer
//! dirty, and once out of the working set it is dropped, not written.
//! `VirtualUnlock` on memory that is not locked takes the pages out of the
//! working set at once (it returns FALSE with `ERROR_NOT_LOCKED`, as
//! expected). The test `tests/pool_reset.rs` measures both.
//!
//! The settings:
//! - `0` (default): nothing is given back; the census line only.
//! - `dry`: no memory call. A page is hashed when it is freed and compared
//!   when the title shows it again: whether the title ever wants a freed
//!   page's old bytes.
//! - `1`: a thread of ours resets runs of pages free and unwritten for
//!   `VICTORY_POOL_GIVE_AFTER_S` (15), past the youngest
//!   `VICTORY_POOL_KEEP_MB` (256) of free pages, at most
//!   `VICTORY_POOL_GIVE_MB_S` (64) a second.
//! - `2`: the same, and `VirtualUnlock` on those runs, so the pages leave the
//!   working set at once.
//!
//! Every page counts the addresses outside the pool that show it
//! ([`Pages::shown`], [`Pages::hidden`], from `Shown::note` and
//! `Shown::forget`), and when it was last written by us or freed. A writer
//! of ours waits while a page is being reset ([`GIVING`]), so its bytes come
//! after the reset and are kept. A page the title shows again after a reset
//! needs nothing: it holds its old bytes or zeros ("does not guarantee that
//! the range operated on with MEM_RESET will contain zeros", VirtualAlloc's
//! page): old bytes if Windows had not dropped it yet, zeros if it had.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use super::{PAGE, SHOWN, Section, Shown};

const MIB: usize = 1 << 20;

/// Sections of this size or less are left out (port 1's 185 MB heap, small
/// allocations): the pools are gigabytes.
const SMALLEST: usize = 256 << 20;

/// What the setting asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Dry,
    Reset,
    Unlock,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Off => "0",
            Mode::Dry => "dry",
            Mode::Reset => "1",
            Mode::Unlock => "2",
        }
    }
}

/// `VICTORY_POOL_GIVE_BACK`: `0` (default), `dry`, `1`, `2`. Under Wine the
/// sections are sparse files (`SEC_COMMIT`): `1` and `2` count only.
pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let asked = std::env::var("VICTORY_POOL_GIVE_BACK").unwrap_or_default();
        let mut mode = match asked.trim() {
            "dry" => Mode::Dry,
            "1" => Mode::Reset,
            "2" => Mode::Unlock,
            _ => Mode::Off,
        };
        if matches!(mode, Mode::Reset | Mode::Unlock) && super::on_wine() {
            tracing::warn!("VICTORY_POOL_GIVE_BACK={} does nothing under Wine (its sections are files): census only", mode.name());
            mode = Mode::Off;
        }
        tracing::info!(
            "title page pool: VICTORY_POOL_GIVE_BACK={} (0: census only, dry: hash at the free and compare when shown again, \
             1: MEM_RESET of free pages, 2: MEM_RESET and VirtualUnlock); pages free and unwritten for {} s \
             (VICTORY_POOL_GIVE_AFTER_S), the youngest {} MB of free pages kept (VICTORY_POOL_KEEP_MB), at most {} MB a second \
             (VICTORY_POOL_GIVE_MB_S)",
            mode.name(),
            after_s(),
            keep_pages() * PAGE / MIB,
            pages_a_second() * PAGE / MIB,
        );
        mode
    })
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// `VICTORY_POOL_GIVE_AFTER_S` (15): a page must be free and unwritten this
/// long before it is given back.
fn after_s() -> u32 {
    static S: OnceLock<u32> = OnceLock::new();
    *S.get_or_init(|| number("VICTORY_POOL_GIVE_AFTER_S", 15).clamp(1, 3600) as u32)
}

/// `VICTORY_POOL_KEEP_MB` (256): the youngest free pages, this many bytes,
/// are left alone (the title takes those first).
fn keep_pages() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| number("VICTORY_POOL_KEEP_MB", 256) as usize * MIB / PAGE)
}

/// `VICTORY_POOL_GIVE_MB_S` (64): the most given back a second.
fn pages_a_second() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| (number("VICTORY_POOL_GIVE_MB_S", 64) as usize * MIB / PAGE).max(1))
}

/// Seconds since the first pool, from 1 (0: never).
fn now_s() -> u32 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs() as u32 + 1
}

// A page's state bits.
/// Written by us, or shown outside the pool, since it was last given back.
const TOUCHED: u8 = 1;
/// Reset (and unlocked, with `2`) since.
const GIVEN: u8 = 2;
/// Being reset now: writers wait.
const GIVING: u8 = 4;
/// Dry: being hashed now.
const HASHING: u8 = 8;
/// Dry: hashed when freed, nothing of ours written since.
const HASHED: u8 = 16;
/// Dry: shown again after the hash; to compare.
const REMAPPED: u8 = 32;
/// Dry: shown again with its old bytes; waiting to see whether a write of
/// ours comes first.
const WATCH: u8 = 64;
/// Freed (its last address outside the pool went) and not shown or written
/// since.
const FREED: u8 = 128;

/// What is known of each page of a section of the pool's size.
pub(super) struct Pages {
    /// Addresses outside the pools that show the page.
    refs: Box<[AtomicU16]>,
    /// [`now_s`] when it was last written by us, freed or shown again.
    stamp: Box<[AtomicU32]>,
    state: Box<[AtomicU8]>,
    /// Dry only: the hash taken when freed.
    hash: Box<[AtomicU64]>,
    /// Dry only: seconds it was free before it was shown again.
    free_for: Box<[AtomicU32]>,
}

impl Pages {
    /// The state of a section of `pages` pages, or `None` for a small one.
    pub(super) fn for_section(pages: usize) -> Option<Pages> {
        if pages.saturating_mul(PAGE) <= SMALLEST {
            return None;
        }
        let dry = mode() == Mode::Dry;
        Some(Pages {
            refs: (0..pages).map(|_| AtomicU16::new(0)).collect(),
            stamp: (0..pages).map(|_| AtomicU32::new(0)).collect(),
            state: (0..pages).map(|_| AtomicU8::new(0)).collect(),
            hash: (0..if dry { pages } else { 0 }).map(|_| AtomicU64::new(0)).collect(),
            free_for: (0..if dry { pages } else { 0 }).map(|_| AtomicU32::new(0)).collect(),
        })
    }

    /// Waits while page `p` is being reset, then changes its state by `f`
    /// (old state to new); the old state.
    fn change(&self, p: usize, f: impl Fn(u8) -> u8) -> u8 {
        loop {
            let s = self.state[p].load(Ordering::SeqCst);
            if s & GIVING != 0 {
                std::thread::yield_now();
                continue;
            }
            let new = f(s);
            if new == s
                || self.state[p].compare_exchange(s, new, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            {
                return s;
            }
        }
    }

    /// Pages `[index, index + n)` are written by us (or read: the same to
    /// us) through the section's view, now. Stamped before the state is
    /// looked at, so that the giver either sees the stamp or the writer sees
    /// it giving and waits until the reset is done.
    pub(super) fn written(&self, index: usize, n: usize) {
        let now = now_s();
        for p in index..(index + n).min(self.refs.len()) {
            self.stamp[p].store(now, Ordering::SeqCst);
            let s = self.change(p, |s| (s | TOUCHED) & !(GIVEN | HASHING | HASHED | REMAPPED | WATCH | FREED));
            if s & GIVEN != 0 {
                COUNTS[WRITTEN_AFTER].fetch_add(1, Ordering::Relaxed);
            }
            if s & WATCH != 0 {
                COUNTS[D_WRITTEN_FIRST].fetch_add(1, Ordering::Relaxed);
            }
            if s & HASHED != 0 && s & REMAPPED == 0 {
                COUNTS[D_WRITTEN_FREE].fetch_add(1, Ordering::Relaxed);
            }
            if s & REMAPPED != 0 {
                COUNTS[D_EARLY].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// One more address outside the pools shows pages `[index, index + n)`.
    pub(super) fn shown(&self, index: usize, n: usize) {
        let now = now_s();
        for p in index..(index + n).min(self.refs.len()) {
            if self.refs[p].fetch_add(1, Ordering::SeqCst) != 0 {
                continue;
            }
            let since = self.stamp[p].swap(now, Ordering::SeqCst);
            let s = self.change(p, |s| {
                let s = (s | TOUCHED) & !(GIVEN | HASHING | FREED | WATCH);
                if s & HASHED != 0 { s | REMAPPED } else { s }
            });
            if s & GIVEN != 0 {
                COUNTS[SHOWN_AFTER].fetch_add(1, Ordering::Relaxed);
            }
            if s & HASHED != 0 && !self.free_for.is_empty() {
                let free = now.saturating_sub(since);
                self.free_for[p].store(free, Ordering::Relaxed);
                COUNTS[D_REMAPPED].fetch_add(1, Ordering::Relaxed);
                let bucket = match free {
                    0 => 0,
                    1..5 => 1,
                    5..15 => 2,
                    15..60 => 3,
                    60..300 => 4,
                    _ => 5,
                };
                COUNTS[D_HISTOGRAM + bucket].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// One address outside the pools no longer shows pages `[index, index +
    /// n)`.
    pub(super) fn hidden(&self, index: usize, n: usize) {
        let now = now_s();
        for p in index..(index + n).min(self.refs.len()) {
            let left = self.refs[p]
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |r| Some(r.saturating_sub(1)))
                .unwrap_or(0)
                .saturating_sub(1);
            if left == 0 {
                self.stamp[p].store(now, Ordering::SeqCst);
                self.state[p].fetch_or(FREED, Ordering::SeqCst);
            }
        }
    }

    /// Sets the count of page `p` after a recount; a page whose count falls
    /// to 0 is freed now.
    fn set_refs(&self, p: usize, n: u16) {
        let old = self.refs[p].swap(n, Ordering::SeqCst);
        if old > 0 && n == 0 {
            self.stamp[p].store(now_s(), Ordering::SeqCst);
            self.state[p].fetch_or(FREED, Ordering::SeqCst);
        }
    }
}

// Counters since the start, in pages unless said ([`COUNTS`]).
const RESET: usize = 0;
const UNLOCKED: usize = 1;
/// Given back, then shown again.
const SHOWN_AFTER: usize = 2;
/// Given back, then written by us.
const WRITTEN_AFTER: usize = 3;
/// Left alone: the title's own view of the pool had it in the working set.
const TITLE_VIEW: usize = 4;
/// Claims given up: shown or written between the look and the claim.
const LOST: usize = 5;
// Dry.
const D_HASHED: usize = 6;
const D_CAPPED: usize = 7;
const D_REMAPPED: usize = 8;
const D_SAME: usize = 9;
const D_OTHER: usize = 10;
const D_WRITTEN_FIRST: usize = 11;
const D_NOT_WRITTEN: usize = 12;
const D_NOT_WRITTEN_LONG: usize = 13;
const D_WRITTEN_FREE: usize = 14;
const D_HISTOGRAM: usize = 15;
/// Dry: shown again, then written by us before the compare.
const D_EARLY: usize = 21;
static COUNTS: [AtomicU64; 22] = [const { AtomicU64::new(0) }; 22];

/// Calls Windows refused: the call's name and its error, how many times.
static REFUSED: Mutex<BTreeMap<(&'static str, i32), u64>> = Mutex::new(BTreeMap::new());

fn refused(call: &'static str) {
    let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    *REFUSED.lock().unwrap_or_else(|e| e.into_inner()).entry((call, error)).or_default() += 1;
}

/// The sections with [`Pages`].
static SECTIONS: Mutex<Vec<Weak<Section>>> = Mutex::new(Vec::new());

/// The pools' ranges as `Shown::pools` has them, for a look without its lock.
static POOLS: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());

/// Whether `at` lies in a pool already found.
pub(super) fn pool_known(at: usize) -> bool {
    POOLS.read().unwrap_or_else(|e| e.into_inner()).iter().any(|&(base, len)| (base..base + len).contains(&at))
}

/// A section with [`Pages`] was made: noted, and the giver started (once).
pub(super) fn register(section: &Arc<Section>) {
    if section.give.is_none() {
        return;
    }
    SECTIONS.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(section));
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = mode();
        if let Err(e) = std::thread::Builder::new().name("victory-pool-giver".into()).spawn(run) {
            tracing::warn!(error = %e, "no thread for the title page pool's census");
        }
    });
}

fn sections() -> Vec<Arc<Section>> {
    let mut all = SECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|s| s.strong_count() > 0);
    all.iter().filter_map(Weak::upgrade).collect()
}

/// A pool was found (`shown.pools` has it now): every count again, without
/// the addresses in a pool. With [`SHOWN`] held for writing, so nothing
/// notes meanwhile; the counts change from their old value to the new one
/// directly (the giver never sees a page in use at 0 on the way).
pub(super) fn recount(shown: &Shown) {
    *POOLS.write().unwrap_or_else(|e| e.into_inner()) = shown.pools.clone();
    let sections = sections();
    let mut counts: HashMap<usize, Vec<u16>> =
        sections.iter().map(|s| (Arc::as_ptr(s) as usize, vec![0u16; s.pages])).collect();
    for (&(section, index), at) in &shown.pages {
        if let Some(c) = counts.get_mut(&section)
            && let Some(n) = c.get_mut(index)
        {
            *n = n.saturating_add(at.iter().filter(|&&at| shown.outside_pools(at)).count() as u16);
        }
    }
    for &(base, len, section, index) in &shown.long {
        if !shown.outside_pools(base) {
            continue;
        }
        if let Some(c) = counts.get_mut(&section) {
            for n in c.iter_mut().skip(index).take(len / PAGE) {
                *n = n.saturating_add(1);
            }
        }
    }
    for s in &sections {
        let (Some(give), Some(c)) = (&s.give, counts.get(&(Arc::as_ptr(s) as usize))) else {
            continue;
        };
        for (p, &n) in c.iter().enumerate() {
            give.set_refs(p, n);
        }
    }
}

/// Hash of page `p` of a view at `window`.
fn hash(window: usize, p: usize) -> u64 {
    let words = (window + p * PAGE) as *const u64;
    let mut h = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..PAGE / 8 {
        // SAFETY: a committed page of our own view of the section, which
        // the caller holds; other writers race as they do on the console.
        let w = unsafe { words.add(i).read_volatile() };
        h = (h ^ w).wrapping_mul(0x0100_0000_01b3).rotate_left(29);
    }
    h
}

fn committed(section: &Section, p: usize) -> bool {
    section.committed[p / 64].load(Ordering::Acquire) >> (p % 64) & 1 != 0
}

/// The thread: once a second (four times in `dry`) the work of the mode;
/// every ten seconds the census line.
fn run() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
    // SAFETY: plain call on this thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
    let mode = mode();
    let tick = if mode == Mode::Dry { 250 } else { 1000 };
    let mut census = Census::default();
    let mut last_line = std::time::Instant::now();
    let mut last_give = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(tick));
        let sections = sections();
        census.look(&sections);
        match mode {
            Mode::Dry => dry(&sections),
            Mode::Reset | Mode::Unlock if last_give.elapsed().as_millis() >= 1000 => {
                last_give = std::time::Instant::now();
                give(&sections, mode == Mode::Unlock);
            }
            _ => {}
        }
        if last_line.elapsed().as_secs() >= 10 {
            last_line = std::time::Instant::now();
            census.resident(&sections);
            census.line(&sections, mode);
        }
    }
}

/// Dry: hashes pages freed in the last two seconds, compares pages shown
/// again, and ends the watch of pages shown with their old bytes.
fn dry(sections: &[Arc<Section>]) {
    let now = now_s();
    let after = after_s();
    let mut hashed = 0usize;
    for s in sections {
        let (Some(give), Some(&window)) = (&s.give, s.window.get()) else {
            continue;
        };
        if window == 0 || give.hash.is_empty() {
            continue;
        }
        for p in 0..s.pages {
            let st = give.state[p].load(Ordering::SeqCst);
            if st & REMAPPED != 0 {
                let h = hash(window, p);
                let same = h == give.hash[p].load(Ordering::Relaxed);
                let done = give.state[p].fetch_update(Ordering::SeqCst, Ordering::SeqCst, |s| {
                    (s & REMAPPED != 0).then_some((s & !(REMAPPED | HASHED)) | if same { WATCH } else { 0 })
                });
                if done.is_ok() {
                    COUNTS[if same { D_SAME } else { D_OTHER }].fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            if st & WATCH != 0 {
                let free = give.free_for[p].load(Ordering::Relaxed);
                let refs = give.refs[p].load(Ordering::SeqCst);
                if (refs == 0 || now.saturating_sub(give.stamp[p].load(Ordering::SeqCst)) >= after)
                    && give.state[p].fetch_and(!WATCH, Ordering::SeqCst) & WATCH != 0
                {
                    COUNTS[D_NOT_WRITTEN].fetch_add(1, Ordering::Relaxed);
                    if free >= after {
                        COUNTS[D_NOT_WRITTEN_LONG].fetch_add(1, Ordering::Relaxed);
                    }
                }
                continue;
            }
            if st & (FREED | TOUCHED | HASHED | HASHING | GIVEN) != FREED | TOUCHED
                || give.refs[p].load(Ordering::SeqCst) != 0
                || now.saturating_sub(give.stamp[p].load(Ordering::SeqCst)) > 2
                || !committed(s, p)
            {
                continue;
            }
            // At most 256 MB read a look: a burst of frees is hashed in part.
            if hashed >= 4096 {
                COUNTS[D_CAPPED].fetch_add(1, Ordering::Relaxed);
                give.state[p].fetch_and(!FREED, Ordering::SeqCst);
                continue;
            }
            if give.state[p].compare_exchange(st, st | HASHING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                continue;
            }
            let h = hash(window, p);
            give.hash[p].store(h, Ordering::Relaxed);
            // Kept only if nothing wrote or showed the page meanwhile (they
            // clear `HASHING`).
            if give.state[p]
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |s| {
                    (s & HASHING != 0).then_some((s & !(HASHING | FREED)) | HASHED)
                })
                .is_ok()
            {
                hashed += 1;
                COUNTS[D_HASHED].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Modes `1` and `2`: the free pages past the youngest kept, free and
/// unwritten long enough, the oldest first, at most a second's worth: reset
/// through our view in runs (and unlocked, `unlock`).
fn give(sections: &[Arc<Section>], unlock: bool) {
    use windows_sys::Win32::Foundation::ERROR_NOT_LOCKED;
    use windows_sys::Win32::System::Memory::{MEM_RESET, PAGE_READWRITE, VirtualAlloc, VirtualUnlock};
    let now = now_s();
    let after = after_s();
    // Free pages not given back: (stamp, section, page).
    let mut free: Vec<(u32, usize, usize)> = Vec::new();
    for (i, s) in sections.iter().enumerate() {
        let (Some(give), Some(&window)) = (&s.give, s.window.get()) else {
            continue;
        };
        if window == 0 {
            continue;
        }
        for p in 0..s.pages {
            if give.refs[p].load(Ordering::Relaxed) == 0
                && give.state[p].load(Ordering::Relaxed) & (TOUCHED | GIVEN | GIVING) == TOUCHED
                && committed(s, p)
            {
                free.push((give.stamp[p].load(Ordering::Relaxed), i, p));
            }
        }
    }
    // The youngest kept; of the rest the oldest first.
    free.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut picked: Vec<(usize, usize)> = free
        .iter()
        .skip(keep_pages())
        .rev()
        .filter(|e| now.saturating_sub(e.0) >= after)
        .take(pages_a_second())
        .map(|e| (e.1, e.2))
        .collect();
    if picked.is_empty() {
        return;
    }
    // Pages the title's own view of the pool has in the working set: the
    // title's CPU or the kernel touched them by that address. Left alone.
    let addresses: Vec<(usize, usize)> = {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        picked
            .iter()
            .enumerate()
            .flat_map(|(k, &(i, p))| shown.at_key(Arc::as_ptr(&sections[i]) as usize, p).into_iter().map(move |at| (k, at)))
            .collect()
    };
    let mut held = vec![false; picked.len()];
    let mut asked: Vec<[usize; 2]> = addresses
        .iter()
        .flat_map(|&(_, at)| (0..PAGE).step_by(4096).map(move |o| [at + o, 0]))
        .collect();
    if !asked.is_empty() {
        use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: our own process; `asked` holds that many entries of two
        // words each, which the call fills in.
        let ok = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) } != 0;
        for (n, a) in asked.iter().enumerate() {
            // Bit 0 of the answer: in the working set. Unknown: held.
            if !ok || a[1] & 1 != 0 {
                held[addresses[n / (PAGE / 4096)].0] = true;
            }
        }
    }
    let mut k = 0;
    picked.retain(|_| {
        k += 1;
        !held[k - 1]
    });
    COUNTS[TITLE_VIEW].fetch_add(held.iter().filter(|&&h| h).count() as u64, Ordering::Relaxed);
    picked.sort_unstable();
    // Runs of at most 64 pages (4 MiB): a writer that meets one waits as
    // long as its reset takes.
    let mut at = 0;
    while at < picked.len() {
        let (i, first) = picked[at];
        let mut n = 1;
        while at + n < picked.len() && n < 64 && picked[at + n] == (i, first + n) {
            n += 1;
        }
        at += n;
        let s = &sections[i];
        let (Some(give), Some(&window)) = (&s.give, s.window.get()) else {
            continue;
        };
        // Claimed page by page; a page shown or written since the look ends
        // the run there.
        let mut claimed = 0;
        for p in first..first + n {
            let won = give.state[p]
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |st| {
                    (st & (TOUCHED | GIVEN | GIVING | HASHING) == TOUCHED).then_some(st | GIVING)
                })
                .is_ok();
            if won
                && give.refs[p].load(Ordering::SeqCst) == 0
                && now.saturating_sub(give.stamp[p].load(Ordering::SeqCst)) >= after
            {
                claimed += 1;
                continue;
            }
            if won {
                give.state[p].fetch_and(!GIVING, Ordering::SeqCst);
            }
            COUNTS[LOST].fetch_add(1, Ordering::Relaxed);
            break;
        }
        if claimed == 0 {
            continue;
        }
        let (base, len) = (window + first * PAGE, claimed * PAGE);
        // SAFETY: committed pages of our own view of a section backed by the
        // page file; nothing of ours writes them while they are claimed.
        let reset = !unsafe { VirtualAlloc(base as *const _, len, MEM_RESET, PAGE_READWRITE) }.is_null();
        if reset {
            COUNTS[RESET].fetch_add(claimed as u64, Ordering::Relaxed);
            // SAFETY: as above; on memory not locked it only takes the pages
            // out of the working set (FALSE with ERROR_NOT_LOCKED).
            if unlock {
                let done = unsafe { VirtualUnlock(base as *const _, len) } != 0;
                let error = std::io::Error::last_os_error().raw_os_error();
                if done || error == Some(ERROR_NOT_LOCKED as i32) {
                    COUNTS[UNLOCKED].fetch_add(claimed as u64, Ordering::Relaxed);
                } else {
                    refused("VirtualUnlock");
                }
            }
        } else {
            refused("VirtualAlloc(MEM_RESET)");
        }
        for p in first..first + claimed {
            give.state[p]
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |st| {
                    Some(if reset { (st & !(GIVING | TOUCHED)) | GIVEN } else { st & !GIVING })
                })
                .ok();
        }
    }
}

/// What the census keeps between lines.
#[derive(Default)]
struct Census {
    /// Most pages in use, most free and touched, at any look.
    most: [u64; 2],
    /// Of the free pages at the last residency look: touched and in our
    /// working set, given back and in it; and when.
    resident: [u64; 2],
    resident_at: Option<std::time::Instant>,
}

impl Census {
    /// Pages: total, in use, free touched, free given, free never touched.
    fn count(sections: &[Arc<Section>]) -> [u64; 5] {
        let mut n = [0u64; 5];
        for s in sections {
            let Some(give) = &s.give else { continue };
            n[0] += s.pages as u64;
            for p in 0..s.pages {
                if give.refs[p].load(Ordering::Relaxed) != 0 {
                    n[1] += 1;
                    continue;
                }
                let st = give.state[p].load(Ordering::Relaxed);
                if st & GIVEN != 0 {
                    n[3] += 1;
                } else if st & TOUCHED != 0 {
                    n[2] += 1;
                } else {
                    n[4] += 1;
                }
            }
        }
        n
    }

    fn look(&mut self, sections: &[Arc<Section>]) {
        let n = Census::count(sections);
        self.most[0] = self.most[0].max(n[1]);
        self.most[1] = self.most[1].max(n[2]);
    }

    /// Every minute: which free pages are in our working set, asked for the
    /// first 4 KiB of each through our view (one call).
    fn resident(&mut self, sections: &[Arc<Section>]) {
        use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if self.resident_at.is_some_and(|at| at.elapsed().as_secs() < 60) {
            return;
        }
        self.resident_at = Some(std::time::Instant::now());
        // (address and answer, given back or not)
        let mut asked: Vec<[usize; 2]> = Vec::new();
        let mut given: Vec<bool> = Vec::new();
        for s in sections {
            let (Some(give), Some(&window)) = (&s.give, s.window.get()) else {
                continue;
            };
            if window == 0 {
                continue;
            }
            for p in 0..s.pages {
                let st = give.state[p].load(Ordering::Relaxed);
                if give.refs[p].load(Ordering::Relaxed) == 0 && st & (TOUCHED | GIVEN) != 0 {
                    asked.push([window + p * PAGE, 0]);
                    given.push(st & GIVEN != 0);
                }
            }
        }
        self.resident = [0, 0];
        if asked.is_empty() {
            return;
        }
        // SAFETY: our own process; `asked` holds that many entries of two
        // words each, which the call fills in.
        if unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) } == 0 {
            return;
        }
        for (a, &g) in asked.iter().zip(&given) {
            if a[1] & 1 != 0 {
                self.resident[usize::from(g)] += 1;
            }
        }
    }

    fn line(&self, sections: &[Arc<Section>], mode: Mode) {
        let mb = |pages: u64| pages * PAGE as u64 / MIB as u64;
        let n = Census::count(sections);
        let c: [u64; 22] = std::array::from_fn(|i| COUNTS[i].load(Ordering::Relaxed));
        let refused: Vec<String> = REFUSED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(&(call, error), n)| format!("{call} error {error} x{n}"))
            .collect();
        tracing::info!(
            "title page pool census (VICTORY_POOL_GIVE_BACK={}): {} sections {} MB, pool range known {}; in use (shown outside the pool) {} MB \
             (most {} MB); free {} MB: touched and kept {} MB (most {} MB), given back {} MB, never touched {} MB; free pages in our \
             working set at the last look ({} s ago, first 4 KiB of each): touched {} MB, given back {} MB; since the start: reset {} MB, \
             unlocked {} MB, shown again after a reset {} MB, written after a reset {} MB, left alone as the title's own view held them \
             {} MB, claims given up {}; calls refused: {}",
            mode.name(),
            sections.iter().filter(|s| s.give.is_some()).count(),
            mb(n[0]),
            if POOLS.read().unwrap_or_else(|e| e.into_inner()).is_empty() { "no" } else { "yes" },
            mb(n[1]),
            mb(self.most[0]),
            mb(n[2] + n[3] + n[4]),
            mb(n[2]),
            mb(self.most[1]),
            mb(n[3]),
            mb(n[4]),
            self.resident_at.map_or(0, |at| at.elapsed().as_secs()),
            mb(self.resident[0]),
            mb(self.resident[1]),
            mb(c[RESET]),
            mb(c[UNLOCKED]),
            mb(c[SHOWN_AFTER]),
            mb(c[WRITTEN_AFTER]),
            mb(c[TITLE_VIEW]),
            c[LOST],
            if refused.is_empty() { "none".to_owned() } else { refused.join(", ") },
        );
        if mode == Mode::Dry {
            let h = &c[D_HISTOGRAM..D_HISTOGRAM + 6];
            tracing::info!(
                "title page pool dry run, pages since the start: {} hashed when freed ({} freed in a burst not hashed); {} shown again \
                 with no write of ours between: {} with the bytes as at the free, {} with other bytes (written while free through the \
                 title's own view or by the kernel), {} written by us before the compare; of those with the bytes as at the free, \
                 {} then written by us first, {} not \
                 written by us within {} s or freed again ({} of them had been free {} s or longer); {} written by us while free \
                 (filled before shown); free before shown again: under 1 s {}, 1-5 s {}, 5-15 s {}, 15-60 s {}, 1-5 min {}, \
                 longer {}",
                c[D_HASHED],
                c[D_CAPPED],
                c[D_REMAPPED],
                c[D_SAME],
                c[D_OTHER],
                c[D_EARLY],
                c[D_WRITTEN_FIRST],
                c[D_NOT_WRITTEN],
                after_s(),
                c[D_NOT_WRITTEN_LONG],
                after_s(),
                c[D_WRITTEN_FREE],
                h[0],
                h[1],
                h[2],
                h[3],
                h[4],
                h[5],
            );
        }
    }
}
