//! DirectStorage's reads into title memory as they complete (round 16).
//!
//! For each 64 KiB page of title memory a read put bytes into lately: the
//! asking number then (`crate::watch::asked_now`, as `crate::synctell`
//! numbers DirectStorage's tellings: an asking numbered at or after it found
//! the bytes there) and when. Two users:
//!
//! - the proof counter on the long-frame line and the frame line's copies
//!   (`crate::host::made`): of the bytes refreshes took again (pages taken
//!   before), those of pages a read put bytes into after the page was last
//!   taken, more than [`EARLY_US`] before the refresh: what a copy at the
//!   read's completion could have taken off the refresh ([`count_again`]);
//! - `VICTORY_COPY_AHEAD` (`crate::shadow::copy_streamed`), handed every read
//!   once the runtime has told the GPU side of it
//!   (`crate::synctell::Telling`'s drop).
//!
//! Page-grained: a read that fills part of a page counts the whole page's
//! bytes taken again (at most a page too many at each end of a read), and a
//! page another write took again as well counts once, as the read's.
//! Always on: a lock and a map entry a page at each read's completion, and
//! a shared lock for each refresh that takes pages again while reads came in
//! the last [`KEEP_US`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{OnceLock, RwLock};

use crate::watch::PAGE;

/// How long a read is remembered.
const KEEP_US: u64 = 4_000_000;

/// A read this long before the refresh could have been copied ahead.
pub(crate) const EARLY_US: u64 = 5_000;

/// Page -> (the asking number a read's bytes were there for, when).
#[allow(clippy::type_complexity)]
static LANDED: RwLock<Option<HashMap<usize, (u64, u64)>>> = RwLock::new(None);
/// When the last read was noted, and when the map was last cut to
/// [`KEEP_US`] ([`now_us`]; 0: never).
static LAST_US: AtomicU64 = AtomicU64::new(0);
static PRUNED_US: AtomicU64 = AtomicU64::new(0);

/// Microseconds since the first call, from 1.
pub(crate) fn now_us() -> u64 {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64 + 1
}

/// A DirectStorage read put its bytes at title addresses `[at, at + len)`,
/// and they are there now (`crate::synctell::title_memory_telling`, on the
/// thread that did the read; it hands the read to
/// `crate::shadow::copy_streamed` once the GPU side has been told).
pub(crate) fn landed(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    note(at, len, crate::watch::asked_now() + 1, now_us());
}

/// [`landed`]'s note, at `now` with asking number `stamp`.
fn note(at: usize, len: usize, stamp: u64, now: u64) {
    {
        let mut map = LANDED.write().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        for page in at / PAGE..(at + len).div_ceil(PAGE) {
            map.insert(page, (stamp, now));
        }
        if now.saturating_sub(PRUNED_US.load(Relaxed)) > 1_000_000 {
            PRUNED_US.store(now, Relaxed);
            map.retain(|_, v| now.saturating_sub(v.1) < KEEP_US);
        }
    }
    LAST_US.store(now, Relaxed);
}

/// What a refresh took again, against the reads: of `runs` (title
/// addresses, `known`: of pages taken before), with `again_at` (each page
/// taken before and taken now, and the asking it was last taken after, in
/// page order), the bytes of each run, those a read put there after the
/// page's last take more than [`EARLY_US`] ago, and within it
/// (`crate::host::made::again`).
pub(crate) fn count_again(runs: &[(usize, usize, bool)], again_at: &[(usize, u64)]) {
    count_again_at(runs, again_at, now_us());
}

fn count_again_at(runs: &[(usize, usize, bool)], again_at: &[(usize, u64)], now: u64) {
    let last = LAST_US.load(Relaxed);
    let recent = last != 0 && now.saturating_sub(last) < KEEP_US;
    let map = recent.then(|| LANDED.read().unwrap_or_else(|e| e.into_inner()));
    let map = map.as_ref().and_then(|m| m.as_ref());
    for &(a, b, known) in runs {
        if !known || a >= b {
            continue;
        }
        let (early, late) = map.map_or((0, 0), |map| split(map, a, b, again_at, now));
        crate::host::made::again(crate::host::made::class_of(b - a), b - a, early, late);
    }
}

/// Of `[a, b)`, the bytes in pages a read put bytes into after the page's
/// last take (`again_at`), more than [`EARLY_US`] before `now`, and within.
fn split(map: &HashMap<usize, (u64, u64)>, a: usize, b: usize, again_at: &[(usize, u64)], now: u64) -> (usize, usize) {
    let (mut early, mut late) = (0, 0);
    let mut at = a;
    while at < b {
        let page = at / PAGE;
        let next = ((page + 1) * PAGE).min(b);
        if let Some(&(stamp, when)) = map.get(&page) {
            let taken = again_at.binary_search_by_key(&page, |w| w.0).map_or(0, |i| again_at[i].1);
            if stamp > taken {
                if now.saturating_sub(when) > EARLY_US {
                    early += next - at;
                } else {
                    late += next - at;
                }
            }
        }
        at = next;
    }
    (early, late)
}

/// The asking number and time of the last read into the page holding title
/// address `at`, if one is remembered.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn last_read(at: usize) -> Option<(u64, u64)> {
    LANDED.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(&(at / PAGE)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page read into after its last take, long enough ago, counts as
    /// early; one read into before its last take does not count; one read
    /// into just now counts as late.
    #[test]
    fn taken_again_bytes_are_split_by_the_reads_before_them() {
        let mut map = HashMap::new();
        let base = 0x7f12_0000_0000usize / PAGE;
        // Page 0: read at asking 10, 9 ms ago; last taken after asking 5.
        map.insert(base, (10, 1_000));
        // Page 1: read at asking 10, but taken after asking 12 since.
        map.insert(base + 1, (10, 1_000));
        // Page 2: read just now.
        map.insert(base + 2, (20, 9_000));
        let again_at = [(base, 5), (base + 1, 12), (base + 2, 5)];
        let now = 10_000;
        let at = base * PAGE;
        assert_eq!(split(&map, at, at + PAGE, &again_at, now), (PAGE, 0));
        assert_eq!(split(&map, at + PAGE, at + 2 * PAGE, &again_at, now), (0, 0));
        assert_eq!(split(&map, at + 2 * PAGE, at + 3 * PAGE, &again_at, now), (0, PAGE));
        // A run over parts of two pages: each part counted with its page.
        assert_eq!(split(&map, at + PAGE / 2, at + PAGE + 100, &again_at, now), (PAGE / 2, 0));
        // A page no read touched: nothing.
        assert_eq!(split(&map, at + 5 * PAGE, at + 6 * PAGE, &again_at, now), (0, 0));
    }

    /// A read is noted for every page it touches, with its asking number.
    #[test]
    fn a_read_is_noted_for_each_page_it_touches() {
        let at = 0x7f34_0000_0000usize + 100;
        note(at, 2 * PAGE, 77, now_us());
        assert_eq!(last_read(at).map(|r| r.0), Some(77));
        assert_eq!(last_read(at + PAGE).map(|r| r.0), Some(77));
        assert_eq!(last_read(at + 2 * PAGE).map(|r| r.0), Some(77), "the read's last bytes are in the third page");
        assert_eq!(last_read(at + 3 * PAGE), None);
    }
}
