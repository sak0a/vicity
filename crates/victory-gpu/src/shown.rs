//! Round 27, `VICTORY_SHOWN_INTERVALS=1` (off by default; a measurement
//! only, nothing is decided by it): what the screen really shows. The frame
//! line counts presents; a picture presented is not one shown, and one shown
//! may stay up for one refresh or for three. After each of the host's
//! presents the swap chain's frame statistics are read
//! (`IDXGISwapChain::GetFrameStatistics`, a cheap query of what the system
//! already knows), and every 5 s one line says how many pictures stayed up
//! for 1, 2, 3, 4 and 5 or more refreshes.
//!
//! How a reading is attributed: the statistics name the last present that
//! reached the screen (`PresentCount`, counted as `Present` calls are) and
//! the refresh it went up at (`PresentRefreshCount`). Between two readings
//! that differ, the present count moved by k and that refresh count by r: the
//! picture up at the first reading and the k - 1 presents after it (all but
//! the one up at the second reading, which is still up) shared those r
//! refreshes. With k = 1, as nearly always when the statistics are read after
//! every present, that is exact: the picture stayed up r refreshes. With k > 1
//! the r refreshes are spread evenly over the k pictures (the first r mod k
//! of them one more), and those that get none are counted as presents that
//! never reached the screen: at least that many did not, since a refresh
//! shows at most one new picture without tearing.
//!
//! Round 28: the statistics are not always current. Without frame generation
//! they were seen to stand still for a second or more while presents went on
//! (readings with no new picture), then to catch up in one reading with k of
//! a hundred. Such a reading tells of pictures that went up in the line's
//! time before, which had too few (96 pictures, then 258 in the next 5 s at
//! 60 Hz: 516 refreshes in a 300-refresh window). A picture is now counted in
//! the line whose time it went up in, as far as that is known: the line's
//! time begins at the sync refresh of the reading that ended the line before,
//! and pictures a reading tells of that went up before it are counted apart
//! ("told late"), not in the line's histogram. The line also gives the
//! refreshes attributed (the histogram's sum, to be checked against the
//! window's sync refreshes) and how long the last picture read has been up
//! (attributed at a later reading).
//!
//! What it cannot see: how the refreshes of a reading with k > 1 really fell
//! among its pictures; a picture shown in part (tearing); presents that reach
//! the screen after the reading before the next one (they are counted at
//! the next); when a picture was presented (latency), only when it went up;
//! the frame generation's own pictures apart from the title's (both count);
//! anything across a reading that fails (`DXGI_ERROR_FRAME_STATISTICS_DISJOINT`
//! when the output changes, other errors): the attribution begins anew after
//! it. The refresh rate is measured, not assumed: the statistics' sync
//! refreshes over their performance counter times.
//!
//! A swap chain that never gives statistics (a flip model one presenting
//! without waiting for the refresh may not, nor FidelityFX frame
//! generation's proxy): said once after [`GIVE_UP`] presents, and silent
//! from then on.
//!
//! For frame generation (FidelityFX's swap chain presents the generated and
//! the real pictures on its own thread; its statistics are those of the
//! real swap chain, counting both): the line also says the pictures shown a
//! second, the share up for 1, 2, 3, 4 and 5 or more refreshes, the same
//! counts from readings with exactly one new picture only (exact; the rest is
//! spread evenly and cannot tell a 2+1 pair from a 1+2 one), the pictures
//! handed to the screen (the statistics' present count moved), and, with
//! frame generation on ([`generated_asked`]), the generated frames asked for
//! beside the real presents: the screen should have been handed one picture
//! for each, so fewer means pictures the swap chain left out; those that got
//! no refresh were replaced before one (skipped), those up 2 or more
//! refreshes waited for a late successor.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

use windows::Win32::Graphics::Dxgi::*;

/// 0: not read yet, 1: off, 2: on, 3: on but the swap chain gives no
/// statistics (silent).
static STATE: AtomicU8 = AtomicU8::new(0);

/// Presents without one reading that said anything, before it is given up.
const GIVE_UP: u64 = 300;

/// A line every this long.
const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Readings whose present count or refresh count moved more than this are
/// not attributed (the window was hidden, the mode changed): the
/// attribution begins anew.
const GAP: u32 = 10_000;

static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

#[cold]
fn read() -> bool {
    let on = crate::switch::on("VICTORY_SHOWN_INTERVALS");
    STATE.store(if on { 2 } else { 1 }, Relaxed);
    if on {
        tracing::info!("VICTORY_SHOWN_INTERVALS=1: refreshes per shown picture, from the swap chain's frame statistics after each present, a line every 5 s");
    }
    on
}

/// Frame generation asked a generated frame before this present
/// (`generated`), told after [`after_present`] by `crate::framegen`.
#[inline]
pub(crate) fn generated_asked(generated: bool) {
    if !generated || STATE.load(Relaxed) != 2 {
        return;
    }
    if let Some(shown) = SHOWN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        shown.generated += 1;
    }
}

/// After a host `Present` (`presented`: it said so) on `swap_chain`.
#[inline]
pub(crate) fn after_present(swap_chain: &IDXGISwapChain3, presented: bool) {
    match STATE.load(Relaxed) {
        2 => {}
        0 if read() => {}
        _ => return,
    }
    read_now(swap_chain, presented);
}

#[cold]
fn read_now(swap_chain: &IDXGISwapChain3, presented: bool) {
    let mut stats = DXGI_FRAME_STATISTICS::default();
    // SAFETY: a plain query of our swap chain.
    let got = unsafe { swap_chain.GetFrameStatistics(&mut stats) };
    let mut held = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    let shown = held.get_or_insert_with(Shown::new);
    shown.presents += u64::from(presented);
    shown.calls += 1;
    match got {
        Ok(()) => shown.reading(&stats),
        Err(e) if e.code() == DXGI_ERROR_FRAME_STATISTICS_DISJOINT => {
            shown.disjoint += 1;
            shown.last = None;
            shown.sync = None;
            shown.window_start = None;
        }
        Err(_) => {
            shown.errors += 1;
            shown.last = None;
            shown.sync = None;
            shown.window_start = None;
        }
    }
    if !shown.said_anything && shown.calls >= GIVE_UP {
        STATE.store(3, Relaxed);
        let (disjoint, errors) = (shown.disjoint, shown.errors);
        *held = None;
        drop(held);
        tracing::info!(
            presents = GIVE_UP,
            disjoint,
            errors,
            "VICTORY_SHOWN_INTERVALS=1: this swap chain gives no frame statistics (presenting without waiting for the refresh, or frame generation's swap chain); nothing more is said"
        );
        return;
    }
    if shown.began.is_some_and(|b| b.elapsed() >= EVERY) {
        let line = shown.line();
        *shown = shown.next_window(Some(counter_now()));
        drop(held);
        tracing::info!("{line}");
    }
}

/// What the readings of one line's time said.
#[derive(Default)]
struct Shown {
    began: Option<std::time::Instant>,
    /// `Present` calls that succeeded, and readings.
    presents: u64,
    calls: u64,
    /// A reading said something (once true, stays: [`GIVE_UP`]).
    said_anything: bool,
    /// The last reading's present count and the refresh it went up at.
    last: Option<(u32, u32)>,
    /// The last reading's sync refresh and its performance counter time.
    sync: Option<(u32, i64)>,
    /// Sync refreshes and their counter time, summed (the refresh rate).
    refreshes: u64,
    qpc: i64,
    /// Pictures up for 1, 2, 3, 4, 5 or more refreshes; presents given none.
    by: [u64; 5],
    never: u64,
    /// Readings with more than one new picture (spread evenly), and moves
    /// too large to attribute.
    spread: u64,
    gaps: u64,
    disjoint: u64,
    errors: u64,
    /// The line's first refresh: the sync refresh of the reading that ended
    /// the line before (`None`: the first line, or after a reading failed).
    window_start: Option<u32>,
    /// The refreshes of the pictures in `by` (their sum, for the reader to
    /// check against the window's sync refreshes).
    attributed: u64,
    /// Pictures a reading of this line told of that went up before the
    /// line's time (the statistics behind), and their refreshes: not in `by`.
    late: u64,
    late_refreshes: u64,
    /// Readings with no new picture.
    still: u64,
    /// At the last reading: refreshes since the last picture read went up
    /// (still up, or the statistics behind; attributed at a later reading).
    pending: u32,
    /// Pictures of readings with one new picture (exact), as `by`.
    exact: [u64; 5],
    /// Pictures handed to the screen: the statistics' present count moved,
    /// over the readings attributed.
    to_screen: u64,
    /// Frame generation: presents with a generated frame asked before them.
    generated: u64,
}

impl Shown {
    fn new() -> Self {
        Shown { began: Some(std::time::Instant::now()), ..Default::default() }
    }

    /// The next line's, after this one's line was said: what the readings
    /// go on from, its time beginning at the last sync refresh read, moved
    /// on by the refreshes since its counter time at the rate measured if
    /// `now` (the performance counter now) is given: statistics standing
    /// still may stand still in their sync refresh too.
    fn next_window(&self, now: Option<i64>) -> Self {
        let start = self.sync.map(|(sync, at)| match now {
            Some(now) if self.qpc > 0 && now > at => {
                let on = (now - at) as f64 * self.refreshes as f64 / self.qpc as f64;
                sync.wrapping_add(on.round().min(f64::from(GAP)) as u32)
            }
            _ => sync,
        });
        Shown {
            said_anything: true,
            last: self.last,
            sync: self.sync,
            window_start: start,
            pending: self.pending,
            ..Shown::new()
        }
    }

    fn reading(&mut self, stats: &DXGI_FRAME_STATISTICS) {
        // (All zero: nothing shown yet, or statistics the swap chain keeps
        // none of.)
        if stats.PresentCount == 0 && stats.SyncRefreshCount == 0 && stats.SyncQPCTime == 0 {
            return;
        }
        self.said_anything = true;
        if let Some((sync, qpc)) = self.sync {
            let moved = stats.SyncRefreshCount.wrapping_sub(sync);
            let took = stats.SyncQPCTime.wrapping_sub(qpc);
            if moved > 0 && moved < GAP && took > 0 {
                self.refreshes += u64::from(moved);
                self.qpc += took;
            }
        }
        self.sync = Some((stats.SyncRefreshCount, stats.SyncQPCTime));
        // (Both are counts of the output's refreshes; a reading where they
        // lie far apart is not split by the line's time, nor said pending.)
        let behind = stats.SyncRefreshCount.wrapping_sub(stats.PresentRefreshCount);
        let comparable = behind < GAP;
        self.pending = if comparable { behind } else { 0 };
        let now = (stats.PresentCount, stats.PresentRefreshCount);
        let Some((count, refresh)) = self.last else {
            self.last = Some(now);
            return;
        };
        let k = now.0.wrapping_sub(count);
        if k == 0 {
            self.still += 1;
            return;
        }
        let r = now.1.wrapping_sub(refresh);
        self.last = Some(now);
        if k >= GAP || r >= GAP {
            self.gaps += 1;
            return;
        }
        self.to_screen += u64::from(k);
        let start = if comparable { self.window_start } else { None };
        self.attribute(k, r, refresh, start);
    }

    /// `r` refreshes from refresh `from` on shared by `k` pictures (see the
    /// module's note): the first `r mod k` of them one more. Those that were
    /// up and gone by `start` (the line's first refresh) are counted apart:
    /// the line before had them to count, but its readings did not tell of
    /// them yet. (One up across `start` is this line's: the line before
    /// could not count it, it was still up.)
    fn attribute(&mut self, k: u32, r: u32, from: u32, start: Option<u32>) {
        self.spread += u64::from(k > 1);
        let (each, more) = (r / k, r % k);
        let gone_by_start = |end: u32| start.is_some_and(|s| (s.wrapping_sub(end) as i32) >= 0);
        let mut up = from;
        for j in 0..k {
            let n = each + u32::from(j < more);
            let end = up.wrapping_add(n);
            if n > 0 && gone_by_start(end) {
                self.late += 1;
                self.late_refreshes += u64::from(n);
            } else {
                self.count(n, 1);
                if k == 1 && n > 0 {
                    self.exact[(n as usize).min(5) - 1] += 1;
                }
            }
            up = end;
        }
    }

    fn count(&mut self, refreshes: u32, pictures: u64) {
        match refreshes {
            0 => self.never += pictures,
            n => {
                self.by[(n as usize).min(5) - 1] += pictures;
                self.attributed += u64::from(n) * pictures;
            }
        }
    }

    fn line(&self) -> String {
        let seconds = self.began.map_or(5.0, |b| b.elapsed().as_secs_f64());
        let hz = if self.qpc > 0 { self.refreshes as f64 * frequency() as f64 / self.qpc as f64 } else { 0.0 };
        let shown: u64 = self.by.iter().sum();
        format!(
            "shown intervals (VICTORY_SHOWN_INTERVALS=1) over {seconds:.1} s: {} presents, {shown} pictures shown: up for 1 refresh {}, 2 {}, 3 {}, 4 {}, 5 or more {}; presents that never reached the screen (at least) {}; \
             readings with more than one new picture (refreshes spread evenly) {}, moves too large to attribute {}; statistics disjoint {}, other errors {}; refresh rate {} (measured from the sync refreshes); \
             refreshes attributed to the pictures shown {} of the window's {} sync refreshes; told late (went up before this line's time, the statistics behind; not counted above) {} pictures, {} refreshes; readings with no new picture {}; the last picture read up for {} refreshes so far (attributed at a later reading)",
            self.presents,
            self.by[0],
            self.by[1],
            self.by[2],
            self.by[3],
            self.by[4],
            self.never,
            self.spread,
            self.gaps,
            self.disjoint,
            self.errors,
            if hz > 0.0 { format!("{hz:.2} Hz") } else { "not known".to_owned() },
            self.attributed,
            self.refreshes,
            self.late,
            self.late_refreshes,
            self.still,
            self.pending,
        ) + &self.more()
    }

    /// The line's figures for frame generation (see the module's note).
    fn more(&self) -> String {
        let seconds = self.began.map_or(5.0, |b| b.elapsed().as_secs_f64()).max(1e-3);
        let shown: u64 = self.by.iter().sum();
        let share = |n: u64| if shown > 0 { 100.0 * n as f64 / shown as f64 } else { 0.0 };
        let exact: u64 = self.exact.iter().sum();
        let mut line = format!(
            "; pictures shown a second {:.1}; up for 1, 2, 3, 4, 5 or more refreshes: {:.1} %, {:.1} %, {:.1} %, {:.1} %, {:.1} %; of them from readings with one new picture (exact) {exact}: 1 {}, 2 {}, 3 {}, 4 {}, 5 or more {}; pictures handed to the screen (the statistics' present count) {}",
            shown as f64 / seconds,
            share(self.by[0]),
            share(self.by[1]),
            share(self.by[2]),
            share(self.by[3]),
            share(self.by[4]),
            self.exact[0],
            self.exact[1],
            self.exact[2],
            self.exact[3],
            self.exact[4],
            self.to_screen,
        );
        if self.generated > 0 {
            let expected = self.presents + self.generated;
            line += &format!(
                "; frame generation: {} generated frames asked for beside {} real presents, {expected} pictures expected on the screen, {} handed to it ({} fewer: left out by the swap chain), {} never up (skipped: replaced before a refresh), {} up 2 or more refreshes (their successor late)",
                self.generated,
                self.presents,
                self.to_screen,
                expected.saturating_sub(self.to_screen),
                self.never,
                self.by[1..].iter().sum::<u64>(),
            );
        }
        line
    }
}

/// The performance counter's ticks a second (the statistics' sync times
/// are in them).
fn frequency() -> i64 {
    let mut ticks = 0;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut ticks) };
    ticks.max(1)
}

/// The performance counter now (the statistics' sync times are in its
/// ticks).
fn counter_now() -> i64 {
    let mut now = 0;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut now) };
    now
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(count: u32, refresh: u32, sync: u32, qpc: i64) -> DXGI_FRAME_STATISTICS {
        DXGI_FRAME_STATISTICS { PresentCount: count, PresentRefreshCount: refresh, SyncRefreshCount: sync, SyncQPCTime: qpc, ..Default::default() }
    }

    /// One new picture a reading: the one before stayed up the refreshes
    /// between their two; two new ones over three refreshes: two and one,
    /// three over two: one never shown.
    #[test]
    fn refreshes_are_given_to_the_pictures_they_showed() {
        let mut s = Shown::new();
        s.reading(&stats(10, 100, 100, 1000));
        s.reading(&stats(11, 102, 102, 1200));
        s.reading(&stats(11, 102, 103, 1300));
        s.reading(&stats(12, 105, 105, 1500));
        assert_eq!(s.by, [0, 1, 1, 0, 0]);
        s.reading(&stats(14, 108, 108, 1800));
        assert_eq!(s.by, [1, 2, 1, 0, 0]);
        s.reading(&stats(17, 110, 110, 2000));
        assert_eq!((s.by[0], s.never), (3, 1));
        assert_eq!(s.spread, 2);
        // The refresh rate from the sync refreshes: 10 over 1000 ticks.
        assert_eq!((s.refreshes, s.qpc), (10, 1000));
        // A jump is not attributed; nor is a reading of nothing.
        s.reading(&stats(90_000, 900_000, 900_000, 9_000_000));
        assert_eq!(s.gaps, 1);
        s.reading(&stats(0, 0, 0, 0));
        assert_eq!(s.by.iter().sum::<u64>() + s.never, 7);
        assert!(s.line().contains("5 or more"));
        // Exact: only the readings with one new picture (2, 3, then 1 at
        // 14 -> 17 was spread); the screen was handed every present moved.
        assert_eq!(s.exact, [0, 1, 1, 0, 0]);
        assert_eq!(s.to_screen, 7);
        assert!(!s.line().contains("frame generation:"));
    }

    /// With frame generation: two pictures a real present expected; the
    /// line says how many the screen got and how many never went up.
    #[test]
    fn frame_generation_is_counted_beside_the_pictures() {
        let mut s = Shown::new();
        s.presents = 3;
        s.generated = 3;
        s.reading(&stats(10, 100, 100, 1000));
        // One new picture a refresh, then two over three, then three over two.
        s.reading(&stats(11, 101, 101, 1100));
        s.reading(&stats(13, 104, 104, 1400));
        s.reading(&stats(15, 105, 105, 1500));
        assert_eq!(s.to_screen, 5);
        assert_eq!(s.exact, [1, 0, 0, 0, 0]);
        let line = s.line();
        assert!(line.contains("3 generated frames asked for beside 3 real presents, 6 pictures expected on the screen, 5 handed to it (1 fewer"), "{line}");
        assert!(line.contains("1 never up"), "{line}");
        assert!(line.contains("pictures shown a second"), "{line}");
    }

    #[test]
    fn a_long_picture_counts_as_five_or_more() {
        let mut s = Shown::new();
        s.attribute(1, 7, 0, None);
        s.attribute(1, 5, 7, None);
        s.attribute(1, 0, 12, None);
        assert_eq!((s.by[4], s.never), (2, 1));
        assert_eq!(s.attributed, 12);
    }

    /// Round 28: the sequence of the over-count. 30 pictures a second at
    /// 60 Hz, a reading after every present (every 2 refreshes). In the
    /// first line's time the statistics stand still for its last 60
    /// refreshes; the first reading of the next line tells of the 30
    /// pictures shown meanwhile at once. Before, they went into the second
    /// line's histogram (its refreshes attributed far more than its sync
    /// refreshes); now they are told late, and no line attributes more
    /// refreshes than it had, but for the one picture up across its start.
    #[test]
    fn pictures_told_late_are_not_counted_in_the_next_line() {
        let mut s = Shown::new();
        let (mut count, mut refresh, mut qpc) = (1000u32, 5000u32, 0i64);
        let reading = |s: &mut Shown, count: u32, shown: u32, sync: u32, qpc: i64| s.reading(&stats(count, shown, sync, qpc));
        reading(&mut s, count, refresh, refresh, qpc);
        // 300 refreshes: 120 of them read as they go, then 180 with the
        // statistics standing at the last picture read.
        for step in 1..=150u32 {
            let sync = 5000 + 2 * step;
            qpc += 200;
            if step <= 60 {
                count += 1;
                refresh += 2;
            }
            reading(&mut s, count, refresh, sync, qpc);
        }
        assert_eq!(s.by[1], 60);
        assert_eq!(s.attributed, 120);
        assert_eq!(s.refreshes, 300);
        assert_eq!(s.still, 90);
        assert_eq!(s.pending, 180);
        assert!(s.line().contains("refreshes attributed to the pictures shown 120 of the window's 300 sync refreshes"));
        // The next line: the first reading catches up with 90 pictures
        // (180 refreshes, all gone by its start), then goes on as before.
        let mut t = s.next_window(None);
        assert_eq!(t.window_start, Some(5300));
        // (Cut 400 counter ticks after the last reading's sync time, at 2
        // refreshes per 200 ticks: 4 refreshes on.)
        assert_eq!(s.next_window(Some(qpc + 400)).window_start, Some(5304));
        let mut sync = 5300;
        for step in 0..150u32 {
            sync += 2;
            qpc += 200;
            if step == 0 {
                count += 90;
                refresh = sync - 2;
            } else {
                count += 1;
                refresh += 2;
            }
            reading(&mut t, count, refresh, sync, qpc);
        }
        assert_eq!((t.late, t.late_refreshes), (90, 180));
        // 149 pictures gone in the line's time and the one up across its
        // start: never more than its 300 refreshes.
        assert_eq!(t.by.iter().sum::<u64>(), 149);
        assert!(t.attributed <= t.refreshes, "{} > {}", t.attributed, t.refreshes);
        assert_eq!(t.refreshes, 300);
        // Before the fix all 239 would have been in the histogram: 478
        // refreshes in a 300-refresh window.
        assert_eq!(t.by.iter().sum::<u64>() + t.late, 239);
    }
}
