//! The tick meter (`VICTORY_TICK_METER=1`, and with `VICTORY_ANTILAG2=1`;
//! off by default, a measurement only): how long from the title's game tick
//! (`victory_loader::tick_hook`, after Anti-Lag 2's wait there) to the return
//! of our Present of the frame that tick made. Honest name: "input sample to
//! our Present call". It leaves out the pad poll, the compositor and the
//! screen; all three are the same with and without Anti-Lag 2, so the
//! difference between two runs or phases still holds
//! (`D:\victory-runs\research\hdr-antilag-fable-1206.md`, 2e, "How to
//! measure").
//!
//! Pairing: the title's frame passes three of its threads (tick, render,
//! submit) and is presented a tick or two after its tick began, with no
//! number we see on both ends. So ticks and presents are paired by count: a
//! present takes the oldest tick not yet taken. That starts again (the ticks
//! waiting are dropped) when the ticks stop for a while (the loading screen
//! presents without ticks, a pause) and when more ticks wait than any frame
//! could be behind (the counts drifted). A present with no tick waiting is
//! counted apart.
//!
//! Every [`EVERY`] one line: the median and 95th percentile of the paired
//! times, ticks and presents (ticks a presented frame), the ticks waiting at
//! a present (frames in flight), the tick's thread, the title's pad readings
//! (`current_reading`) a tick on that thread and elsewhere, and Anti-Lag 2's
//! state and wait. Off: one relaxed load at each tick, present and reading.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// A line every this long.
pub(crate) const EVERY: Duration = Duration::from_secs(10);
/// Ticks this far apart: the ticks stopped in between; start again.
const GAP: Duration = Duration::from_millis(250);
/// More ticks waiting than this: the counts drifted; start again.
const MOST_WAITING: usize = 8;
/// A pair further apart than this is not one (a stall, a pause): dropped.
const LONGEST: Duration = Duration::from_secs(1);

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
/// The tick's thread (the first seen), 0 before.
static TICK_THREAD: AtomicU32 = AtomicU32::new(0);
/// The title's pad readings on the tick's thread and elsewhere, this window.
static READS_TICK_THREAD: AtomicU64 = AtomicU64::new(0);
static READS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);

static METER: Mutex<Option<Meter>> = Mutex::new(None);

/// Whether a switch's value asks for it (`1`, `on`, `true`).
pub(crate) fn parse(set: Option<&str>) -> bool {
    matches!(set.map(str::trim), Some("1" | "on" | "true"))
}

/// Whether the meter runs: `VICTORY_TICK_METER`, or Anti-Lag 2 asked for.
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        2 => true,
        1 => false,
        _ => read(),
    }
}

#[cold]
fn read() -> bool {
    let on = parse(std::env::var("VICTORY_TICK_METER").ok().as_deref()) || crate::antilag::asked();
    STATE.store(1 + u8::from(on), Relaxed);
    on
}

fn thread_id() -> u32 {
    // SAFETY: no arguments.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

/// At the title's tick, after Anti-Lag 2's wait there (`waited`: how long
/// the driver held it, `None` without Anti-Lag 2 on).
pub(crate) fn tick(waited: Option<Duration>) {
    if !on() {
        return;
    }
    let thread = thread_id();
    let _ = TICK_THREAD.compare_exchange(0, thread, Relaxed, Relaxed);
    let now = Instant::now();
    let mut held = METER.lock().unwrap_or_else(|e| e.into_inner());
    held.get_or_insert_with(|| Meter::new(now)).tick(now, thread != TICK_THREAD.load(Relaxed), waited);
}

/// After our Present of a title frame returned.
pub(crate) fn presented() {
    if !on() {
        return;
    }
    let now = Instant::now();
    let line = {
        let mut held = METER.lock().unwrap_or_else(|e| e.into_inner());
        let meter = held.get_or_insert_with(|| Meter::new(now));
        meter.present(now);
        if now.duration_since(meter.window_start) < EVERY {
            return;
        }
        let reads = (READS_TICK_THREAD.swap(0, Relaxed), READS_ELSEWHERE.swap(0, Relaxed));
        meter.close(now, reads)
    };
    if let Some(line) = line {
        line.say(TICK_THREAD.load(Relaxed), crate::antilag::state());
    }
}

/// At each of the title's pad readings (`current_reading`).
pub fn input_read() {
    if !on() {
        return;
    }
    let tick = TICK_THREAD.load(Relaxed);
    if tick != 0 && thread_id() == tick {
        READS_TICK_THREAD.fetch_add(1, Relaxed);
    } else {
        READS_ELSEWHERE.fetch_add(1, Relaxed);
    }
}

/// The value at quantile `q` (0 to 1) of `sorted` (nearest rank); 0 when
/// empty.
pub(crate) fn quantile(sorted: &[f32], q: f64) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// The pairing and one window's counts.
pub(crate) struct Meter {
    /// Ticks begun, not yet taken by a present.
    waiting: VecDeque<Instant>,
    last_tick: Option<Instant>,
    window_start: Instant,
    /// Paired times, in ms.
    times: Vec<f32>,
    /// Anti-Lag 2's waits at the tick, in ms.
    waits: Vec<f32>,
    ticks: u64,
    /// Ticks on another thread than the first tick's.
    ticks_elsewhere: u64,
    presents: u64,
    /// Presents with no tick waiting.
    unpaired: u64,
    /// Ticks waiting at each paired present, summed.
    in_flight: u64,
    restarts: u64,
}

/// One window's line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Line {
    pub seconds: f32,
    pub median_ms: f32,
    pub p95_ms: f32,
    pub paired: usize,
    pub ticks: u64,
    pub ticks_elsewhere: u64,
    pub presents: u64,
    pub unpaired: u64,
    pub in_flight: f32,
    pub restarts: u64,
    pub wait_median_ms: f32,
    pub wait_p95_ms: f32,
    pub waits: usize,
    pub reads_tick_thread: u64,
    pub reads_elsewhere: u64,
}

impl Meter {
    pub(crate) fn new(now: Instant) -> Meter {
        Meter {
            waiting: VecDeque::with_capacity(MOST_WAITING + 1),
            last_tick: None,
            window_start: now,
            times: Vec::with_capacity(512),
            waits: Vec::with_capacity(512),
            ticks: 0,
            ticks_elsewhere: 0,
            presents: 0,
            unpaired: 0,
            in_flight: 0,
            restarts: 0,
        }
    }

    fn restart(&mut self) {
        if !self.waiting.is_empty() {
            self.restarts += 1;
            self.waiting.clear();
        }
    }

    pub(crate) fn tick(&mut self, now: Instant, elsewhere: bool, waited: Option<Duration>) {
        if self.last_tick.is_some_and(|t| now.duration_since(t) > GAP) || self.waiting.len() >= MOST_WAITING {
            self.restart();
        }
        self.last_tick = Some(now);
        self.waiting.push_back(now);
        self.ticks += 1;
        self.ticks_elsewhere += u64::from(elsewhere);
        if let Some(w) = waited {
            self.waits.push(w.as_micros() as f32 / 1e3);
        }
    }

    pub(crate) fn present(&mut self, now: Instant) {
        self.presents += 1;
        let waiting = self.waiting.len() as u64;
        match self.waiting.pop_front() {
            None => self.unpaired += 1,
            Some(t) => {
                let took = now.duration_since(t);
                if took > LONGEST {
                    self.restart();
                } else {
                    self.in_flight += waiting;
                    self.times.push(took.as_micros() as f32 / 1e3);
                }
            }
        }
    }

    /// Ends the window at `now` with the pad readings counted in it: its
    /// line, `None` when nothing ticked in it (loading, menus).
    pub(crate) fn close(&mut self, now: Instant, (reads_tick_thread, reads_elsewhere): (u64, u64)) -> Option<Line> {
        let seconds = now.duration_since(self.window_start).as_secs_f32();
        self.window_start = now;
        let ticks = std::mem::take(&mut self.ticks);
        self.times.sort_by(f32::total_cmp);
        self.waits.sort_by(f32::total_cmp);
        let line = Line {
            seconds,
            median_ms: quantile(&self.times, 0.5),
            p95_ms: quantile(&self.times, 0.95),
            paired: self.times.len(),
            ticks,
            ticks_elsewhere: std::mem::take(&mut self.ticks_elsewhere),
            presents: std::mem::take(&mut self.presents),
            unpaired: std::mem::take(&mut self.unpaired),
            in_flight: if self.times.is_empty() { 0.0 } else { self.in_flight as f32 / self.times.len() as f32 },
            restarts: std::mem::take(&mut self.restarts),
            wait_median_ms: quantile(&self.waits, 0.5),
            wait_p95_ms: quantile(&self.waits, 0.95),
            waits: self.waits.len(),
            reads_tick_thread,
            reads_elsewhere,
        };
        self.times.clear();
        self.waits.clear();
        self.in_flight = 0;
        (ticks > 0).then_some(line)
    }
}

impl Line {
    fn say(&self, tick_thread: u32, antilag: &str) {
        let per = |n: u64, of: u64| if of == 0 { 0.0 } else { n as f64 / of as f64 };
        let wait = if self.waits == 0 {
            String::new()
        } else {
            format!(", its wait median {:.1} ms, p95 {:.1} ms", self.wait_median_ms, self.wait_p95_ms)
        };
        tracing::info!(
            "tick meter: tick to our Present median {:.1} ms, p95 {:.1} ms ({} frames paired in {:.1} s); {} ticks, {} presents \
             ({:.2} ticks a presented frame), {:.2} ticks in flight at a present, {} presents without a tick, {} restarts; \
             tick thread {tick_thread} ({} ticks elsewhere); pad readings {:.2} a tick on the tick thread, {} elsewhere; \
             Anti-Lag 2 {antilag}{wait} (VICTORY_TICK_METER)",
            self.median_ms,
            self.p95_ms,
            self.paired,
            self.seconds,
            self.ticks,
            self.presents,
            per(self.ticks, self.presents),
            self.in_flight,
            self.unpaired,
            self.restarts,
            self.ticks_elsewhere,
            per(self.reads_tick_thread, self.ticks),
            self.reads_elsewhere,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_parsing() {
        assert!(!parse(None));
        assert!(!parse(Some("")));
        assert!(!parse(Some("0")));
        assert!(!parse(Some("off")));
        assert!(parse(Some("1")));
        assert!(parse(Some(" 1 ")));
        assert!(parse(Some("on")));
        assert!(parse(Some("true")));
    }

    #[test]
    fn quantiles_by_nearest_rank() {
        assert_eq!(quantile(&[], 0.5), 0.0);
        assert_eq!(quantile(&[7.0], 0.5), 7.0);
        assert_eq!(quantile(&[7.0], 0.95), 7.0);
        let v: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        assert_eq!(quantile(&v, 0.5), 50.0);
        assert_eq!(quantile(&v, 0.95), 95.0);
        assert_eq!(quantile(&v, 1.0), 100.0);
        assert_eq!(quantile(&v, 0.0), 1.0);
        assert_eq!(quantile(&[1.0, 2.0, 3.0, 4.0], 0.5), 2.0);
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Steady: a tick every 33 ms, each presented 50 ms after it began (one
    /// tick ahead waiting at each present).
    #[test]
    fn steady_ticks_pair_with_their_presents() {
        let t0 = Instant::now();
        let mut m = Meter::new(t0);
        for i in 0..100u64 {
            m.tick(t0 + ms(33 * i), false, None);
            if i >= 1 {
                m.present(t0 + ms(33 * (i - 1) + 50));
            }
        }
        let line = m.close(t0 + ms(3400), (200, 3)).unwrap();
        assert_eq!(line.paired, 99);
        assert_eq!(line.median_ms, 50.0);
        assert_eq!(line.p95_ms, 50.0);
        assert_eq!(line.ticks, 100);
        assert_eq!(line.presents, 99);
        assert_eq!(line.unpaired, 0);
        assert_eq!(line.restarts, 0);
        // The tick of the next frame has begun at each present.
        assert_eq!(line.in_flight, 2.0);
        assert_eq!(line.waits, 0);
        assert_eq!((line.reads_tick_thread, line.reads_elsewhere), (200, 3));
        // The window is reset; one with no tick says nothing.
        assert!(m.close(t0 + ms(3500), (0, 0)).is_none());
    }

    #[test]
    fn the_median_and_p95_of_mixed_times() {
        let t0 = Instant::now();
        let mut m = Meter::new(t0);
        // 20 frames: 19 of 40 ms, one of 90 ms.
        for i in 0..20u64 {
            let at = t0 + ms(100 * i);
            m.tick(at, false, Some(ms(i % 3)));
            m.present(at + ms(if i == 7 { 90 } else { 40 }));
        }
        let line = m.close(t0 + ms(2100), (0, 0)).unwrap();
        assert_eq!(line.paired, 20);
        assert_eq!(line.median_ms, 40.0);
        assert_eq!(line.p95_ms, 40.0);
        // With 19 of 40 and 1 of 90 the 95th percentile is the 19th: 40;
        // the maximum is 90.
        assert_eq!(quantile(&m.times, 1.0), 0.0, "cleared after the line");
        assert_eq!(line.waits, 20);
        assert_eq!(line.wait_median_ms, 1.0);
        assert_eq!(line.wait_p95_ms, 2.0);
    }

    /// Presents with no tick (the loading screen) are counted apart; ticks
    /// that stop for a while are dropped before the next one.
    #[test]
    fn loading_presents_and_gaps_start_again() {
        let t0 = Instant::now();
        let mut m = Meter::new(t0);
        for i in 0..5u64 {
            m.present(t0 + ms(30 * i));
        }
        // Two ticks, one presented, then the ticks stop for a second.
        m.tick(t0 + ms(200), false, None);
        m.tick(t0 + ms(233), false, None);
        m.present(t0 + ms(260));
        m.tick(t0 + ms(1300), false, None);
        assert_eq!(m.waiting.len(), 1, "the tick left waiting before the gap was dropped");
        m.present(t0 + ms(1340));
        let line = m.close(t0 + ms(1400), (0, 0)).unwrap();
        assert_eq!(line.unpaired, 5);
        assert_eq!(line.restarts, 1);
        assert_eq!(line.paired, 2);
        assert_eq!(line.median_ms, 40.0);
        assert_eq!(line.p95_ms, 60.0);
    }

    /// Ticks with no presents (more than any frame could be behind): the
    /// counts drifted, start again.
    #[test]
    fn drifting_counts_start_again() {
        let t0 = Instant::now();
        let mut m = Meter::new(t0);
        for i in 0..(MOST_WAITING as u64 + 1) {
            m.tick(t0 + ms(10 * i), true, None);
        }
        assert_eq!(m.waiting.len(), 1);
        m.present(t0 + ms(100));
        let line = m.close(t0 + ms(200), (0, 0)).unwrap();
        assert_eq!(line.restarts, 1);
        assert_eq!(line.ticks_elsewhere, MOST_WAITING as u64 + 1);
        assert_eq!(line.paired, 1);
        assert_eq!(line.median_ms, 20.0);
    }

    /// A pair further apart than [`LONGEST`] is no pair.
    #[test]
    fn a_stalled_pair_is_dropped() {
        let t0 = Instant::now();
        let mut m = Meter::new(t0);
        m.tick(t0, false, None);
        m.tick(t0 + ms(30), false, None);
        m.present(t0 + ms(1500));
        let line = m.close(t0 + ms(1600), (0, 0)).unwrap();
        assert_eq!(line.paired, 0);
        assert_eq!(line.restarts, 1);
        assert_eq!(line.median_ms, 0.0);
    }
}
