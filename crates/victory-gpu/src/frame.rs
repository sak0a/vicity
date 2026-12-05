//! Frame pacing: the title sets a frame interval and waits for each frame
//! to begin. Ours is a clock started by the first interval set, ticking
//! once per interval; the token is the frame number. Each event kind
//! (origin, vblank, flip) happens once per tick, so two waits for the same
//! kind never end on the same tick: the title polls the origin
//! with "token on time-out" (starting its next frame at once) and is paced
//! by a blocking wait for the flip before each present.
//!
//! shortcut: event offsets are ignored (every event is at the tick); tie
//! the clock to presentation if a title paces by them.
//!
//! `VICTORY_FRAME_INTERVAL_MS=<ms>` ticks at that interval whatever the
//! title sets (16.667: 60 a second; 0: no wait at all, every wait ends at
//! once); unset, the title's interval as before. The loader gives the title
//! the matching frame rate too (`victory_loader::frame_rate`), as the title
//! would otherwise keep to its 30 with a limiter of its own.
//!
//! `VICTORY_FRAME_FOLLOW=1` (off by default): the clock follows what the
//! scene can hold ([`follow`]). When the times between frame beginnings
//! come in badly alternating pairs (the clock never sleeps, the title is
//! paced by our Present every second frame), the blocking wait holds each
//! frame to an interval of its own, counted from the last blocking wait's
//! end: up at once to what the scene took, down 2 % a frame while the wait
//! sleeps more than the slack asked for, never below the clock's interval
//! nor above what frames took without it, not at all above 45 ms
//! (load-in), and let go for a while when held frames come out longer than
//! before. Off, the waits are as before
//! (`D:\victory-runs\research\frame-pairs.md`, section 6).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::object::{HRESULT, S_FALSE, S_OK, This};

/// What a wait returns when its time is up first.
const TIMEOUT: HRESULT = S_FALSE;
/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// Make the frame's token even if the wait times out (the title starts the
/// frame early).
const TOKEN_ON_TIMEOUT: u32 = 2;
const SIXTIETH: Duration = Duration::from_micros(16_667);

/// `VICTORY_FRAME_INTERVAL_MS`: the interval asked for in place of the
/// title's (zero: no wait). Read once; the overlay's menu changes it after
/// ([`ours`], [`interval_changed`]).
pub(crate) fn asked() -> Option<Duration> {
    static ASKED: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        let spec = std::env::var("VICTORY_FRAME_INTERVAL_MS").ok()?;
        let ms = parse_ms(&spec);
        match ms {
            Some(d) => tracing::info!(interval = ?d, "frame interval of ours in place of the title's (VICTORY_FRAME_INTERVAL_MS)"),
            None => tracing::warn!(spec, "VICTORY_FRAME_INTERVAL_MS: expected milliseconds from 0 to 1000; the title's interval kept"),
        }
        ms
    })
}

/// `16.667` → 16,667 us; 0 → zero; negative, more than a second or not a
/// number → `None`.
fn parse_ms(spec: &str) -> Option<Duration> {
    let ms = spec.trim().parse::<f64>().ok().filter(|ms| ms.is_finite() && (0.0..=1000.0).contains(ms))?;
    Some(Duration::from_nanos((ms * 1e6).round() as u64))
}

struct Clock {
    start: Instant,
    interval: Duration,
    /// The tick number at `start` (ticks go on across interval changes).
    first: u64,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);
static FRAME: AtomicU64 = AtomicU64::new(0);

fn clock() -> std::sync::MutexGuard<'static, Option<Clock>> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method: a frame every `length` microseconds. The period is how
/// many intervals a frame may take to reach the display (pipeline depth),
/// not part of the rate.
pub(crate) extern "system" fn set_interval(
    _: This,
    _output: This,
    length: u32,
    _period: u32,
    _flags: u32,
) -> HRESULT {
    let asked_by_title = match length {
        0 => SIXTIETH,
        us => Duration::from_micros(u64::from(us)),
    };
    TITLE_INTERVAL_US.store(asked_by_title.as_micros() as u64, Ordering::Relaxed);
    let interval = ours().unwrap_or(asked_by_title);
    tracing::info!(?interval, title = ?asked_by_title, "frame interval");
    restart(interval);
    S_OK
}

/// The interval the title set last (us; 0: none yet).
static TITLE_INTERVAL_US: AtomicU64 = AtomicU64::new(0);

/// Our interval in place of the title's, as the menu has it now
/// (`crate::live::FRAME_INTERVAL_*`, from `VICTORY_FRAME_INTERVAL_MS`).
fn ours() -> Option<Duration> {
    if !crate::live::FRAME_INTERVAL_SET.get() {
        return None;
    }
    let ms = f64::from(crate::live::FRAME_INTERVAL_MS.get());
    (ms.is_finite() && (0.0..=1000.0).contains(&ms)).then(|| Duration::from_nanos((ms * 1e6).round() as u64))
}

/// A new interval from now, after the last tick handed out.
fn restart(interval: Duration) {
    let first = LAST
        .iter()
        .map(|t| t.load(Ordering::Relaxed))
        .max()
        .unwrap_or(0);
    *clock() = Some(Clock {
        start: Instant::now(),
        interval,
        first,
    });
}

/// The menu changed our interval: the clock ticks at it (or at the title's
/// again) from now.
pub(crate) fn interval_changed() {
    let title = match TITLE_INTERVAL_US.load(Ordering::Relaxed) {
        0 => SIXTIETH,
        us => Duration::from_micros(us),
    };
    let interval = ours().unwrap_or(title);
    tracing::info!(?interval, ?title, "frame interval (the overlay's menu)");
    restart(interval);
    // (The title's own rate is 30.)
    let ms = ours().map_or(1000.0 / 30.0, |d| d.as_secs_f64() * 1000.0);
    crate::overlay::frame_interval(ms);
    if crate::live::FRAME_INTERVAL_SET.get() {
        crate::overlay::save("frame_interval_ms", &format!("{:.3}", crate::live::FRAME_INTERVAL_MS.get()));
    }
}

/// The interval the clock ticks at now (as `next_tick` would start it).
fn clock_interval() -> Duration {
    let now = clock().as_ref().map(|c| c.interval);
    now.unwrap_or_else(|| ours().unwrap_or(SIXTIETH))
}

/// The interval the clock ticks at now, and the title's (`None`: not set yet).
pub(crate) fn intervals() -> (Option<Duration>, Option<Duration>) {
    let now = clock().as_ref().map(|c| c.interval);
    let title = match TITLE_INTERVAL_US.load(Ordering::Relaxed) {
        0 => None,
        us => Some(Duration::from_micros(us)),
    };
    (now, title)
}

/// Device method: events are scheduled at every tick.
pub(crate) extern "system" fn schedule(
    _: This,
    _kind: u32,
    _offset: u32,
    _list: *const u8,
    _flags: u32,
) -> HRESULT {
    S_OK
}

/// Frames begun so far (frame waits that ended).
pub(crate) fn current() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

/// For tests of what is done once a frame.
#[cfg(test)]
pub(crate) fn test_advance() {
    FRAME.fetch_add(1, Ordering::Relaxed);
}

/// Per event kind (origin, vblank, flip and later kinds): the last tick a
/// wait for it ended on.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn last(kind: u32) -> &'static AtomicU64 {
    &LAST[(kind as usize).min(LAST.len() - 1)]
}

/// The next tick after now and after the last one a wait for `kind` ended
/// on (an event happens once per tick: a wait woken a little early must not
/// let the next one end on the same tick), and how long until it.
fn next_tick(kind: u32) -> (u64, Duration) {
    let mut clock = clock();
    let c = clock.get_or_insert_with(|| Clock {
        start: Instant::now(),
        interval: ours().unwrap_or(SIXTIETH),
        first: 0,
    });
    if c.interval.is_zero() {
        // No wait: every wait ends at once, on a tick of its own.
        let tick = last(kind).load(Ordering::Relaxed) + 1;
        return (tick, Duration::ZERO);
    }
    let elapsed = c.start.elapsed().as_nanos();
    let interval = c.interval.as_nanos().max(1);
    let tick =
        (c.first + (elapsed / interval + 1) as u64).max(last(kind).load(Ordering::Relaxed) + 1);
    let at = u128::from(tick - c.first) * interval;
    (
        tick,
        Duration::from_nanos(at.saturating_sub(elapsed) as u64),
    )
}

/// Device method: blocks until the next tick (or the time-out); an origin
/// wait then hands out the new frame's token. Other events keep the token
/// the title passes. Ticks are absolute (start plus whole intervals), so
/// lateness never accumulates.
pub(crate) extern "system" fn wait(
    _: This,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    let origin = kind == ORIGIN;
    // A change of the title's settings the overlay's menu asked for may be
    // taken here, on the title's thread (one load while none waits).
    #[cfg(windows)]
    crate::overlay::feed::title_thread_point();
    let (mut tick, mut wait) = next_tick(kind);
    let limit = Duration::from_millis(u64::from(timeout_ms));
    // A blocking wait for an event that has happened since the last wait
    // for it ended (a frame took longer than a tick) ends at once, on the
    // tick that passed: sleeping on to the next one cost 17 ms of every
    // 730 ms frame (run 58: "2.0 frame waits sleeping 16.8 ms"). Polls (a
    // time-out shorter than a tick) answer as before.
    // `VICTORY_LATE_WAITS=1` sleeps to the next tick, as before.
    static SLEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*SLEEP.get_or_init(|| std::env::var_os("VICTORY_LATE_WAITS").is_some_and(|v| v == "1"))
        && limit >= wait
        && tick > last(kind).load(Ordering::Relaxed) + 1
    {
        tick -= 1;
        wait = Duration::ZERO;
    }
    // `VICTORY_FRAME_FOLLOW=1`: the blocking (pacing) wait may hold the
    // frame to the interval the scene can hold, counted from the last
    // pacing wait's end; polls (a time-out shorter than a tick, the title's
    // origin poll has none) are not held (off: one load, the wait as above).
    let following = follow::on();
    let pacing = following && !limit.is_zero() && limit >= clock_interval();
    wait = followed(pacing, wait, limit, || follow::held(Instant::now()));
    let _called = crate::timeline::span("the title's frame wait");
    let hr = if wait > limit {
        std::thread::sleep(limit);
        TIMEOUT
    } else {
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        last(kind).fetch_max(tick, Ordering::Relaxed);
        S_OK
    };
    #[cfg(all(windows, feature = "diagnostics"))]
    {
        use crate::copystat::{C, add};
        add(C::PaceWaits, 1);
        add(C::PaceUs, wait.min(limit).as_micros() as u64);
    }
    let mut begun = None;
    // A frame begun on a time-out takes no tick: its flip still does.
    if origin && (hr == S_OK || flags & TOKEN_ON_TIMEOUT != 0) {
        // Tokens count frames (consecutive), not ticks.
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        begun = Some(frame);
        pace::begun();
        // (When, among the lane's stages: `VICTORY_SUBMIT_STAGES`.)
        crate::stages::title_frame_begun();
        // Compacted sizes whose list was not seen submitted in time go into
        // their slots (`VICTORY_BVH_SIZE_ANSWER_AT`; one atomic load when
        // none wait).
        crate::bvh_sizes::frame_begun(frame);
        if !token.is_null() {
            // SAFETY: checked non-null; the title passes its token.
            unsafe { token.write(frame) };
        }
    }
    if following {
        // What the pacing wait slept (one that timed out is no pacing
        // end), and the frame this wait began.
        follow::ended(wait, pacing && hr == S_OK, begun);
    }
    #[cfg(feature = "diagnostics")]
    tracing::debug!(
        kind,
        timeout_ms,
        flags,
        hr,
        tick,
        wait_us = wait.as_micros() as u64,
        frame = current(),
        "frame wait"
    );
    hr
}

/// The wait with the hold of the clock that follows the scene
/// (`VICTORY_FRAME_FOLLOW`): off, the wait as it is, and `held` is not
/// asked. A hold only lengthens a wait, and only one whose time-out is long
/// enough for it: polls (the title's origin poll has none) answer as
/// before, a hold never turns into a time-out.
fn followed(on: bool, wait: Duration, limit: Duration, held: impl FnOnce() -> Duration) -> Duration {
    if !on {
        return wait;
    }
    let held = held();
    if held > wait && held <= limit { held } else { wait }
}

/// The frame clock that follows what the scene can hold
/// (`VICTORY_FRAME_FOLLOW=1`, off by default; with the diagnostics build
/// `VICTORY_AB=<s>,VICTORY_FRAME_FOLLOW` turns it on and off by phases).
///
/// Why: at a clock faster than the scene the waits never sleep, and frames
/// reach the screen in long/short pairs (15 / 57 ms at a 36 ms mean); a
/// fixed slower clock (25 or 27.78 fps) removed them where the scene could
/// hold it, but a fixed one fits one scene only
/// (`D:\victory-runs\research\frame-pairs.md`, section 6).
///
/// Signal, per frame: the time between frame beginnings and what the pacing
/// wait slept in it. The title waits twice a frame: the origin poll that
/// begins the frame (no time-out) and one blocking wait about 5 ms later,
/// before its Present (round 7: "2.0 frame waits" a frame). The rule
/// ([`Rule`]) holds frames only while they alternate badly; the blocking
/// wait then ends no sooner than the interval after the last blocking wait
/// ended, like the fixed clock's ticks: a frame longer than the hold finds
/// it passed and goes on at once, so a hold shorter than the frames costs
/// nothing. (Counted from the frame beginning, as first written, the hold
/// slept about hold - 5 ms in every frame whatever its length: 17 ms a
/// frame in the boat, 24.4 -> 30.2 ms a frame.)
///
/// Tunables, read once: `VICTORY_FRAME_FOLLOW_SLACK_MS` (0.5),
/// `VICTORY_FRAME_FOLLOW_DOWN` (0.02 a frame), `VICTORY_FRAME_FOLLOW_MAX_MS`
/// (45; `_MOST_MS` as the research note calls it is read too),
/// `VICTORY_FRAME_FOLLOW_RATIO` (0.6) and `VICTORY_FRAME_FOLLOW_LONG_MS`
/// (45): two intervals alternate badly when the shorter is under the ratio
/// of the longer or the longer is over that; `VICTORY_FRAME_FOLLOW_WORSE_MS`
/// (1.0) and `VICTORY_FRAME_FOLLOW_OFF_S` (10): a hold whose frames are on
/// average that much longer than before it is let go, and the rule stays
/// off that long. A line every 5 s says what it did.
mod follow {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    pub(super) const SWITCH: &str = "VICTORY_FRAME_FOLLOW";

    /// Whether the clock follows the scene now: the switch, read once
    /// (diagnostics: its A/B phase, one atomic load).
    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        let on = *ON.get_or_init(|| crate::switch::on(SWITCH));
        #[cfg(all(windows, feature = "diagnostics"))]
        {
            static BIT: OnceLock<Option<u32>> = OnceLock::new();
            if let Some(bit) = *BIT.get_or_init(|| crate::ab::bit(SWITCH)) {
                return crate::ab::on(bit);
            }
        }
        on
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) struct Tune {
        /// The slack a held frame is given over what the scene took (ms).
        pub(super) slack_ms: f64,
        /// How much shorter the interval gets a frame while there is more
        /// slack than that (share).
        pub(super) down: f64,
        /// Above this (ms) frames are not held at all (load-in, scene changes).
        pub(super) most_ms: f64,
        /// Two intervals alternate badly when the shorter is under this
        /// share of the longer ...
        pub(super) ratio: f64,
        /// ... or the longer is over this (ms).
        pub(super) long_ms: f64,
        /// A hold whose frames are on average this much longer (ms) than
        /// before it is let go ...
        pub(super) worse_ms: f64,
        /// ... and the rule stays off for this long (s of frames).
        pub(super) off_s: f64,
    }

    impl Default for Tune {
        fn default() -> Self {
            Tune { slack_ms: 0.5, down: 0.02, most_ms: 45.0, ratio: 0.6, long_ms: 45.0, worse_ms: 1.0, off_s: 10.0 }
        }
    }

    fn tune() -> Tune {
        static TUNE: OnceLock<Tune> = OnceLock::new();
        *TUNE.get_or_init(|| {
            let read = |name: &str, default: f64, fits: fn(f64) -> bool| -> f64 {
                let Ok(text) = std::env::var(name) else {
                    return default;
                };
                match text.trim().parse::<f64>().ok().filter(|v| v.is_finite() && fits(*v)) {
                    Some(v) => v,
                    None => {
                        tracing::warn!(name, text, default, "frame clock following the scene: not a number in range, the default kept");
                        default
                    }
                }
            };
            let d = Tune::default();
            let most = if std::env::var_os("VICTORY_FRAME_FOLLOW_MAX_MS").is_none()
                && std::env::var_os("VICTORY_FRAME_FOLLOW_MOST_MS").is_some()
            {
                "VICTORY_FRAME_FOLLOW_MOST_MS"
            } else {
                "VICTORY_FRAME_FOLLOW_MAX_MS"
            };
            let t = Tune {
                slack_ms: read("VICTORY_FRAME_FOLLOW_SLACK_MS", d.slack_ms, |v| (0.0..=20.0).contains(&v)),
                down: read("VICTORY_FRAME_FOLLOW_DOWN", d.down, |v| v > 0.0 && v <= 0.5),
                most_ms: read(most, d.most_ms, |v| (1.0..=1000.0).contains(&v)),
                ratio: read("VICTORY_FRAME_FOLLOW_RATIO", d.ratio, |v| v > 0.0 && v < 1.0),
                long_ms: read("VICTORY_FRAME_FOLLOW_LONG_MS", d.long_ms, |v| (1.0..=1000.0).contains(&v)),
                worse_ms: read("VICTORY_FRAME_FOLLOW_WORSE_MS", d.worse_ms, |v| (0.0..=20.0).contains(&v)),
                off_s: read("VICTORY_FRAME_FOLLOW_OFF_S", d.off_s, |v| (0.0..=3600.0).contains(&v)),
            };
            tracing::info!(
                slack_ms = t.slack_ms,
                down = t.down,
                most_ms = t.most_ms,
                ratio = t.ratio,
                long_ms = t.long_ms,
                worse_ms = t.worse_ms,
                off_s = t.off_s,
                "the frame clock follows what the scene can hold (VICTORY_FRAME_FOLLOW): frames that alternate badly are held at \
                 the blocking frame wait, counted from the last one's end; a hold that makes frames longer is let go"
            );
            t
        })
    }

    /// What the rule did, since it was last taken (for the 5 s line).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct Counts {
        /// Times it began to hold (the frames alternated).
        pub(super) armed: u32,
        /// Times a late frame raised the interval.
        pub(super) ups: u32,
        /// Times it let go because the interval went over the ceiling.
        pub(super) ceiling: u32,
        /// Times it let go because the interval came down to the clock's own.
        pub(super) floor: u32,
        /// Times it let go because the frames were longer than before it.
        pub(super) worse: u32,
    }

    /// Intervals the rule looks back on to arm; their mean is "before".
    const LOOK: usize = 16;
    /// Frames of the mean while held.
    const MEAN: usize = 32;
    /// Frames held before their mean is judged.
    const SETTLE: usize = 16;

    /// Puts `v` at the end of `ring` (oldest first); `seen`: how many are real.
    fn push<const N: usize>(ring: &mut [f64; N], seen: &mut usize, v: f64) {
        ring.rotate_left(1);
        ring[N - 1] = v;
        *seen = (*seen + 1).min(N);
    }

    /// The mean of the last `n` of `ring` (`seen` real ones).
    fn mean<const N: usize>(ring: &[f64; N], seen: usize, n: usize) -> f64 {
        let n = n.min(seen).max(1);
        ring[N - n..].iter().sum::<f64>() / n as f64
    }

    /// The rule, with no clock or sleep in it: fed once a frame with the
    /// time since the frame before began and what the waits slept in it,
    /// it says what interval to hold the next frame to (`None`: not held,
    /// the clock as without the switch).
    ///
    /// - not held: holds when the last 16 intervals alternate badly (each
    ///   two: the shorter under `ratio` of the longer, or the longer over
    ///   `long_ms`; the direction changing every frame), at the lower of
    ///   their mean ("before", the rate without a hold, from the same
    ///   frames that alternate, so the scene before them does not count)
    ///   and the mean of the last 4, plus the slack; not when either mean
    ///   plus the slack is over the ceiling (load-in pairs);
    /// - held, the frame late (its wait slept nothing): up at once to the
    ///   mean of the last 4 plus the slack if that is more, but never over
    ///   "before" plus the slack (a hold above what the frames took unheld
    ///   can only lower the rate);
    /// - held, slept more than the slack: down by `down`;
    /// - held, slept the slack or less: kept;
    /// - held 16 frames or more: when the mean of the last (up to 32) held
    ///   intervals is more than `worse_ms` over "before", let go at once and
    ///   stay off for `off_s` (counted in frame time);
    /// - the ceiling is on the interval held to, not on single intervals
    ///   (the pairs' long one is 57 ms): a late frame whose raise would go
    ///   past it lets go (load-in and scene changes are never held), and it
    ///   does not hold when the alternating frames' mean is past it;
    /// - never below the clock's interval (`floor_ms`, the user's cap); a
    ///   step down to it lets go (the clock alone holds the scene then).
    pub(super) struct Rule {
        tune: Tune,
        /// The last intervals between frame beginnings (ms), oldest first.
        recent: [f64; LOOK],
        /// How many of them are real (up to `LOOK`).
        seen: usize,
        /// The intervals since it armed, and how many are real.
        held: [f64; MEAN],
        held_seen: usize,
        /// The mean of the frames not held when it armed last (ms; 0: never).
        before_ms: f64,
        /// Frame time left with the rule off after a hold made frames longer (ms).
        off_ms: f64,
        /// The interval frames are held to (ms).
        hold: Option<f64>,
        pub(super) counts: Counts,
    }

    impl Rule {
        pub(super) fn new(tune: Tune) -> Self {
            Rule {
                tune,
                recent: [0.0; LOOK],
                seen: 0,
                held: [0.0; MEAN],
                held_seen: 0,
                before_ms: 0.0,
                off_ms: 0.0,
                hold: None,
                counts: Counts::default(),
            }
        }

        /// The interval frames are held to now (ms; `None`: not held).
        pub(super) fn hold(&self) -> Option<f64> {
            self.hold
        }

        /// The mean of the frames not held when it armed last (ms; 0: never).
        pub(super) fn before_ms(&self) -> f64 {
            self.before_ms
        }

        /// Whether it is kept off after a hold made frames longer.
        pub(super) fn kept_off(&self) -> bool {
            self.off_ms > 0.0
        }

        /// Forgets the intervals and lets go (what it did stays counted).
        pub(super) fn restart(&mut self) {
            *self = Rule { counts: self.counts, ..Rule::new(self.tune) };
        }

        /// Whether the last `LOOK` intervals alternate badly.
        fn alternating(&self) -> bool {
            let (r, t) = (&self.recent, &self.tune);
            self.seen >= LOOK
                && r.windows(2).all(|w| {
                    let (short, long) = (w[0].min(w[1]), w[0].max(w[1]));
                    short < t.ratio * long || long > t.long_ms
                })
                && r.windows(3).all(|w| (w[1] - w[0]) * (w[2] - w[1]) < 0.0)
        }

        /// One frame: `interval_ms` since the one before began, `slept_ms`
        /// what its pacing wait slept, `floor_ms` the clock's own interval.
        pub(super) fn feed(&mut self, interval_ms: f64, slept_ms: f64, floor_ms: f64) -> Option<f64> {
            push(&mut self.recent, &mut self.seen, interval_ms);
            let t = self.tune;
            if floor_ms >= t.most_ms {
                // The clock alone is at the ceiling or slower: nothing to hold.
                self.hold = None;
                return None;
            }
            let last4 = mean(&self.recent, self.seen, 4);
            let hold = self.hold;
            self.hold = match hold {
                None => {
                    if self.off_ms > 0.0 {
                        self.off_ms -= interval_ms;
                        return None;
                    }
                    let before = mean(&self.recent, self.seen, LOOK);
                    if last4.max(before) + t.slack_ms > t.most_ms || !self.alternating() {
                        return None;
                    }
                    let at = last4.min(before) + t.slack_ms;
                    self.counts.armed += 1;
                    self.before_ms = before;
                    self.held_seen = 0;
                    Some(at.max(floor_ms))
                }
                Some(ms) => {
                    push(&mut self.held, &mut self.held_seen, interval_ms);
                    if self.held_seen >= SETTLE && mean(&self.held, self.held_seen, MEAN) > self.before_ms + t.worse_ms {
                        // Holding made the frames longer than without it:
                        // let go, and stay off a while.
                        self.counts.worse += 1;
                        self.off_ms = t.off_s * 1e3;
                        self.hold = None;
                        return None;
                    }
                    let up = last4 + t.slack_ms;
                    if slept_ms <= 0.0 && up > t.most_ms {
                        // Late, and past the ceiling: load-in or a scene change.
                        self.counts.ceiling += 1;
                        None
                    } else if slept_ms <= 0.0 {
                        // Late: up at once, not over what the frames took unheld.
                        let up = up.min(self.before_ms + t.slack_ms);
                        if up > ms {
                            self.counts.ups += 1;
                        }
                        Some(ms.max(up).max(floor_ms))
                    } else if slept_ms > t.slack_ms {
                        let down = ms * (1.0 - t.down);
                        if down <= floor_ms {
                            self.counts.floor += 1;
                            None
                        } else {
                            Some(down)
                        }
                    } else {
                        Some(ms.max(floor_ms))
                    }
                }
            };
            self.hold
        }
    }

    /// What the 5 s line sums up.
    struct Window {
        since: Instant,
        frames: u32,
        held: u32,
        sum_ms: f64,
        /// Of the frames held.
        held_sum_ms: f64,
        slept_ms: f64,
        /// The first of two intervals, waiting for its second.
        first: Option<f64>,
        pairs: u32,
        shorter_ms: f64,
        longer_ms: f64,
    }

    impl Window {
        fn new(since: Instant) -> Self {
            Window {
                since,
                frames: 0,
                held: 0,
                sum_ms: 0.0,
                held_sum_ms: 0.0,
                slept_ms: 0.0,
                first: None,
                pairs: 0,
                shorter_ms: 0.0,
                longer_ms: 0.0,
            }
        }
    }

    struct State {
        rule: Rule,
        /// The last frame begun (its number, when).
        begun: Option<(u64, Instant)>,
        /// When the last pacing (blocking) wait ended: holds count from it.
        paced: Option<Instant>,
        /// What the pacing waits slept since the last frame beginning.
        slept: Duration,
        window: Window,
    }

    static STATE: Mutex<Option<State>> = Mutex::new(None);

    fn state() -> std::sync::MutexGuard<'static, Option<State>> {
        STATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the rule has never been fed (the switch was off all along).
    #[cfg(test)]
    pub(super) fn untouched() -> bool {
        state().is_none()
    }

    /// How long a pacing wait must still hold the frame from `now` (zero:
    /// not held): until the interval held to has passed since the last
    /// pacing wait ended. A frame longer than that finds it passed.
    pub(super) fn held(now: Instant) -> Duration {
        let state = state();
        let Some(s) = state.as_ref() else {
            return Duration::ZERO;
        };
        match (s.rule.hold(), s.paced) {
            (Some(ms), Some(at)) => (at + Duration::from_secs_f64(ms / 1e3)).saturating_duration_since(now),
            _ => Duration::ZERO,
        }
    }

    /// A wait ended, having slept `slept`; `paced`: it was the pacing
    /// (blocking) wait and ended on its tick; `begun`: the frame it began.
    pub(super) fn ended(slept: Duration, paced: bool, begun: Option<u64>) {
        let floor_ms = begun.map(|_| super::clock_interval().as_secs_f64() * 1e3);
        let now = Instant::now();
        let mut state = state();
        let s = state.get_or_insert_with(|| State {
            rule: Rule::new(tune()),
            begun: None,
            paced: None,
            slept: Duration::ZERO,
            window: Window::new(now),
        });
        if paced {
            s.paced = Some(now);
            s.slept += slept;
        }
        let (Some(frame), Some(floor_ms)) = (begun, floor_ms) else {
            return;
        };
        let slept_ms = std::mem::take(&mut s.slept).as_secs_f64() * 1e3;
        let Some((_, last)) = s.begun.replace((frame, now)).filter(|&(last, _)| last + 1 == frame) else {
            // The first frame, or frames were begun with the switch off (an
            // A/B phase): begin afresh.
            s.rule.restart();
            return;
        };
        let interval_ms = (now - last).as_secs_f64() * 1e3;
        // (Held: a hold was in force during this frame.)
        let was = s.rule.hold();
        let hold = s.rule.feed(interval_ms, slept_ms, floor_ms);
        let w = &mut s.window;
        w.frames += 1;
        if was.is_some() {
            w.held += 1;
            w.held_sum_ms += interval_ms;
        }
        w.sum_ms += interval_ms;
        w.slept_ms += slept_ms;
        match w.first.take() {
            None => w.first = Some(interval_ms),
            Some(first) => {
                w.pairs += 1;
                w.shorter_ms += first.min(interval_ms);
                w.longer_ms += first.max(interval_ms);
            }
        }
        if now - w.since >= Duration::from_secs(5) {
            let c = std::mem::take(&mut s.rule.counts);
            let frames = f64::from(w.frames);
            let pairs = f64::from(w.pairs.max(1));
            let free = w.frames - w.held;
            tracing::info!(
                frames = w.frames,
                held_pct = format_args!("{:.0}", 100.0 * f64::from(w.held) / frames),
                interval_ms = format_args!("{:.2}", hold.unwrap_or(0.0)),
                floor_ms = format_args!("{:.2}", floor_ms),
                mean_ms = format_args!("{:.2}", w.sum_ms / frames),
                before_ms = format_args!("{:.2}", s.rule.before_ms()),
                held_mean_ms = format_args!("{:.2}", if w.held > 0 { w.held_sum_ms / f64::from(w.held) } else { 0.0 }),
                free_mean_ms = format_args!("{:.2}", if free > 0 { (w.sum_ms - w.held_sum_ms) / f64::from(free) } else { 0.0 }),
                shorter_ms = format_args!("{:.1}", w.shorter_ms / pairs),
                longer_ms = format_args!("{:.1}", w.longer_ms / pairs),
                slept_ms = format_args!("{:.2}", w.slept_ms / frames),
                armed = c.armed,
                stepped_up = c.ups,
                let_go_at_ceiling = c.ceiling,
                let_go_at_floor = c.floor,
                let_go_worse = c.worse,
                kept_off = s.rule.kept_off(),
                "frame clock following the scene (VICTORY_FRAME_FOLLOW): share of frames held, the interval held to now (0: not held), \
                 times between frame beginnings (mean; before: of the frames not held when it armed last; of the frames held and not \
                 held in these 5 s; shorter / longer of each two), what the pacing wait slept a frame, times armed, stepped up, let go \
                 at the ceiling, at the floor and because the held frames were longer than before (then kept off a while)"
            );
            *w = Window::new(now);
        }
    }
}

/// How even the frames are (`VICTORY_TIMER_LOG=1`): the times between frame
/// beginnings, logged every 5 s by bands, with the pairs of a short frame
/// next to a long one (a 16/33 alternation shows as many of them).
mod pace {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Upper edges of the bands, in milliseconds (the last band is open).
    const BANDS: [f64; 6] = [12.0, 20.0, 28.0, 38.0, 55.0, 70.0];

    struct Stats {
        since: Instant,
        last: Option<Instant>,
        last_ms: f64,
        bands: [u32; 7],
        sum_ms: f64,
        max_ms: f64,
        n: u32,
        alternations: u32,
    }

    static STATS: Mutex<Option<Stats>> = Mutex::new(None);

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_TIMER_LOG").is_ok_and(|v| v.trim() == "1"))
    }

    pub(super) fn begun() {
        if !on() {
            return;
        }
        let now = Instant::now();
        let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
        let s = stats.get_or_insert_with(|| Stats {
            since: now,
            last: None,
            last_ms: 0.0,
            bands: [0; 7],
            sum_ms: 0.0,
            max_ms: 0.0,
            n: 0,
            alternations: 0,
        });
        if let Some(last) = s.last.replace(now) {
            let ms = (now - last).as_secs_f64() * 1e3;
            let band = BANDS.iter().position(|&edge| ms < edge).unwrap_or(BANDS.len());
            s.bands[band] += 1;
            s.sum_ms += ms;
            s.max_ms = s.max_ms.max(ms);
            if s.n > 0 && (ms < 20.0 && s.last_ms > 28.0 || ms > 28.0 && s.last_ms < 20.0) {
                s.alternations += 1;
            }
            s.last_ms = ms;
            s.n += 1;
        }
        if now - s.since >= Duration::from_secs(5) && s.n > 0 {
            tracing::info!(
                frames = s.n,
                mean_ms = format_args!("{:.2}", s.sum_ms / f64::from(s.n)),
                max_ms = format_args!("{:.1}", s.max_ms),
                bands = ?s.bands,
                alternations = s.alternations,
                "frame pacing: times between frame beginnings (bands <12, <20, <28, <38, <55, <70, more ms)"
            );
            s.since = now;
            s.bands = [0; 7];
            s.sum_ms = 0.0;
            s.max_ms = 0.0;
            s.n = 0;
            s.alternations = 0;
        }
    }
}

/// Device method: no statistics are kept, so none are returned.
pub(crate) extern "system" fn statistics(
    _: This,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_milliseconds() {
        assert_eq!(parse_ms("16.667"), Some(Duration::from_micros(16_667)));
        assert_eq!(parse_ms(" 8.333 "), Some(Duration::from_micros(8_333)));
        assert_eq!(parse_ms("0"), Some(Duration::ZERO));
        assert_eq!(parse_ms("-1"), None);
        assert_eq!(parse_ms("1001"), None);
        assert_eq!(parse_ms("NaN"), None);
        assert_eq!(parse_ms("fast"), None);
    }

    #[test]
    fn waits_end_on_ticks_and_count_frames() {
        let null = std::ptr::null();
        assert_eq!(set_interval(null, null, 2_000, 1, 0), S_OK);
        let mut first = 0;
        assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut first), S_OK);
        let before = Instant::now();
        let mut second = 0;
        assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut second), S_OK);
        assert!(second > first);
        // At the tick, not at the time-out (a busy PC may wake it late).
        assert!(before.elapsed() <= Duration::from_millis(500));
        assert_eq!(wait(null, 0, 0, std::ptr::null(), 0, &mut second), TIMEOUT);
        // Tokens count frames, a frame started early on a time-out too.
        let mut early = 0;
        let flags = TOKEN_ON_TIMEOUT;
        assert_eq!(
            wait(null, 0, 0, std::ptr::null(), flags, &mut early),
            TIMEOUT
        );
        let mut next = 0;
        assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut next), S_OK);
        assert!(early == second + 1 && next == early + 1);
        assert!(LAST[0].load(Ordering::Relaxed) >= 2);

        // The title's loop (the clock is global, so in the same test): an
        // origin poll that times out (and starts the frame), then a
        // blocking flip wait. Each flip takes its own tick.
        const FLIP: u32 = 2;
        // (The ticks are far apart, and it may take a few tries: a busy PC
        // wakes a wait tens of milliseconds late at times.)
        assert_eq!(set_interval(null, null, 60_000, 3, 0), S_OK);
        let mut token = 0;
        let mut four = || -> Vec<u64> {
            (0..4)
                .map(|_| {
                    let _ = wait(null, 0, 0, std::ptr::null(), TOKEN_ON_TIMEOUT, &mut token);
                    assert_eq!(
                        wait(null, FLIP, u32::MAX, std::ptr::null(), 0, &mut token),
                        S_OK
                    );
                    LAST[2].load(Ordering::Relaxed)
                })
                .collect()
        };
        let mut flips = four();
        for _ in 0..10 {
            if flips.windows(2).all(|w| w[1] == w[0] + 1) {
                break;
            }
            flips = four();
        }
        assert!(flips.windows(2).all(|w| w[1] == w[0] + 1), "{flips:?}");
        // Even when a flip wait begins on the tick another just ended on.
        let (tick, _) = next_tick(FLIP);
        assert!(tick > flips[3]);
        // `VICTORY_FRAME_FOLLOW` off: none of these waits reached the rule.
        if !follow::on() {
            assert!(follow::untouched());
        }
    }

    use super::follow::{Counts, Rule, Tune};

    const CAP: f64 = 16.667;

    /// A scene that alternates between `pair` when its frames are not held,
    /// and holds `can` ms evenly when they are held to that or more (the
    /// waits sleep the rest); fed to `rule` for `frames` frames.
    fn scene(rule: &mut Rule, frames: usize, pair: (f64, f64), can: f64, floor: f64) -> Vec<Option<f64>> {
        (0..frames)
            .map(|n| {
                let (interval, slept) = match rule.hold() {
                    None => (if n % 2 == 0 { pair.0 } else { pair.1 }, 0.0),
                    Some(ms) => (ms.max(can), (ms - can).max(0.0)),
                };
                rule.feed(interval, slept, floor)
            })
            .collect()
    }

    /// Arms a rule on 15 / 57 ms pairs: after 16 intervals, at their mean
    /// (36) plus the slack.
    fn armed(floor: f64) -> Rule {
        let mut rule = Rule::new(Tune::default());
        for n in 0..16 {
            rule.feed([15.0, 57.0][n % 2], 0.0, floor);
        }
        assert_eq!(rule.hold(), Some(36.5));
        assert_eq!(rule.before_ms(), 36.0);
        rule
    }

    #[test]
    fn even_and_tolerable_frames_are_never_held() {
        let mut rule = Rule::new(Tune::default());
        for _ in 0..200 {
            assert_eq!(rule.feed(36.0, 0.0, CAP), None);
        }
        // The car: even and faster.
        for _ in 0..200 {
            assert_eq!(rule.feed(22.7, 0.0, CAP), None);
        }
        // A capped scene that holds the cap (the clock sleeps).
        for _ in 0..200 {
            assert_eq!(rule.feed(CAP, 5.0, CAP), None);
        }
        // Uneven within the band: the boat of round 7 (25.4 / 34.8, which
        // the first rule held, 24.4 -> 30.2 ms a frame), the coffee shop of
        // round 7 (31.3 / 35.0), the title's frame beginnings and Present
        // returns of round 5 (30 / 43, 31.5 / 40).
        for pair in [[25.4, 34.8], [31.3, 35.0], [30.0, 43.0], [31.5, 40.0]] {
            for n in 0..200 {
                assert_eq!(rule.feed(pair[n % 2], 0.0, CAP), None, "{pair:?}");
            }
        }
        // Long and short, but not changing every frame.
        for n in 0..200 {
            assert_eq!(rule.feed([15.0, 57.0, 57.0][n % 3], 0.0, CAP), None);
        }
        assert_eq!(rule.counts, Counts::default());
    }

    #[test]
    fn badly_alternating_frames_are_held_near_their_mean() {
        // The coffee shop of round 5: 15 / 57 ms pairs, 36 ms held evenly
        // (the 36 ms cap run). Held after 16 intervals at their mean plus
        // the slack, and kept there (it sleeps the slack, not more).
        let mut rule = Rule::new(Tune::default());
        let held = scene(&mut rule, 300, (15.0, 57.0), 36.0, CAP);
        assert!(held[..15].iter().all(Option::is_none), "{held:?}");
        assert!(held[15..].iter().all(|h| *h == Some(36.5)), "{held:?}");
        assert_eq!(rule.counts, Counts { armed: 1, ..Counts::default() });

        // A scene that holds less than the pairs' mean: down to it plus the
        // slack at most (36.5 * 0.98^9 = 30.43).
        let mut rule = Rule::new(Tune::default());
        let held = scene(&mut rule, 300, (15.0, 57.0), 30.0, CAP);
        let last = held.last().copied().flatten().unwrap();
        assert!(last > 30.0 && last <= 30.5, "{held:?}");
        assert_eq!(rule.counts, Counts { armed: 1, ..Counts::default() });
    }

    #[test]
    fn a_hold_that_makes_frames_longer_is_let_go_and_kept_off() {
        // Pairs of 36 ms on average, but held evenly the scene needs 40: the
        // hold is never raised over the mean before it (36 + 0.5), and after
        // 16 held frames of 40 ms (over 36 + 1) it is let go.
        let mut rule = Rule::new(Tune::default());
        let held = scene(&mut rule, 32, (15.0, 57.0), 40.0, CAP);
        assert!(held[15..31].iter().all(|h| *h == Some(36.5)), "{held:?}");
        assert_eq!(held[31], None);
        assert_eq!(rule.counts, Counts { armed: 1, worse: 1, ..Counts::default() });
        assert!(rule.kept_off());
        // Off for 10 s of frames (270 frames of 36 ms on average: 9.7 s),
        // though the frames still alternate ...
        assert!(scene(&mut rule, 270, (15.0, 57.0), 40.0, CAP).iter().all(Option::is_none));
        // ... then it may try again.
        assert!(scene(&mut rule, 40, (15.0, 57.0), 40.0, CAP).iter().any(Option::is_some));
        assert_eq!(rule.counts.armed, 2);
    }

    #[test]
    fn slack_walks_the_interval_down_to_the_floor() {
        // A cap of 25 ms, a scene that could do 10 ms: 2 % a frame, then the
        // clock's own interval (not held).
        let mut rule = armed(25.0);
        let mut ms = 36.5;
        let mut steps = 0;
        while let Some(next) = rule.feed(ms, ms - 10.0, 25.0) {
            assert!((next - ms * 0.98).abs() < 1e-9 && next > 25.0, "{ms} then {next}");
            ms = next;
            steps += 1;
            assert!(steps < 100);
        }
        // 36.5 * 0.98^18 = 25.37: 18 steps, about 0.5 s at these intervals.
        assert_eq!(steps, 18);
        assert_eq!(rule.counts, Counts { armed: 1, floor: 1, ..Counts::default() });
        // The scene holds the cap evenly then: left to the clock.
        for _ in 0..100 {
            assert_eq!(rule.feed(25.0, 15.0, 25.0), None);
        }
    }

    #[test]
    fn the_ceiling_lets_go_and_a_later_fast_scene_is_not_held() {
        // Load-in after the coffee shop: late frames of 50-60 ms.
        let mut rule = armed(CAP);
        assert_eq!(rule.feed(49.7, 0.0, CAP), None);
        for n in 0..100 {
            assert_eq!(rule.feed([49.7, 60.5][n % 2], 0.0, CAP), None);
        }
        // Pairs whose mean is over the ceiling are not held either.
        for n in 0..100 {
            assert_eq!(rule.feed([30.0, 62.0][n % 2], 0.0, CAP), None);
        }
        // The car after it: even and fast, not held back.
        for _ in 0..100 {
            assert_eq!(rule.feed(22.7, 0.0, CAP), None);
        }
        assert_eq!(rule.counts, Counts { armed: 1, ceiling: 1, ..Counts::default() });
        // The coffee shop again: held again after 16 frames of its own, at
        // its own rate (the scene before does not enter "before").
        let held = scene(&mut rule, 60, (15.0, 57.0), 36.0, CAP);
        let first = held.iter().position(Option::is_some).unwrap();
        assert!(first <= 15 && held[first..].iter().all(|h| *h == Some(36.5)), "{held:?}");
        assert_eq!(rule.before_ms(), 36.0);

        // A raise past the ceiling lets go too: late frames of 44.9 ms (each
        // under it, their mean plus the slack over it).
        let mut rule = armed(CAP);
        let mut frames = 0;
        while rule.feed(44.9, 0.0, CAP).is_some() {
            frames += 1;
            assert!(frames < 10);
        }
        assert_eq!(rule.counts, Counts { armed: 1, ceiling: 1, ..Counts::default() });

        // A clock at the ceiling or slower: nothing to hold.
        let mut rule = Rule::new(Tune::default());
        for n in 0..100 {
            assert_eq!(rule.feed([15.0, 57.0][n % 2], 0.0, 45.0), None);
        }
    }

    #[test]
    fn off_the_waits_are_untouched() {
        let ms = Duration::from_millis;
        for (wait, limit) in [(ms(0), ms(0)), (ms(0), ms(1_000)), (ms(5), ms(1_000)), (ms(20), ms(10))] {
            assert_eq!(followed(false, wait, limit, || panic!("the hold asked with the switch off")), wait);
        }
        // On: a hold lengthens a blocking wait, never a poll, never shortens.
        assert_eq!(followed(true, ms(0), ms(1_000), || ms(20)), ms(20));
        assert_eq!(followed(true, ms(0), ms(0), || ms(20)), ms(0));
        assert_eq!(followed(true, ms(0), ms(10), || ms(20)), ms(0));
        assert_eq!(followed(true, ms(30), ms(1_000), || ms(20)), ms(30));
        // A rule that is not held holds nothing, whatever it was fed.
        let mut rule = Rule::new(Tune::default());
        rule.feed(36.0, 0.0, CAP);
        assert_eq!(rule.hold(), None);
    }
}
