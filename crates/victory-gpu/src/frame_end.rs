//! When the title is told that a frame is done (`VICTORY_FRAME_END_FENCE`;
//! round 24; research `title-frame-gate.md`, option O1).
//!
//! The title begins frame N right after the fence of its queue reaches the
//! last value it signalled in frame N-2. That signal comes right after the
//! title's present, so on the lane (`crate::queue::behind`) it is a signal
//! done alone that follows a present with no submission between them: a
//! frame-end signal. Like every signal it goes behind the flights in the air
//! (`crate::host::late_signal`) and is set when the relay has landed them,
//! its landing point.
//!
//! - `landed` (the default): as before, byte for byte; the frame-end signals
//!   are only looked for with `VICTORY_SUBMIT_STAGES` (their counts in the
//!   `F` rows, their sets in the `B` rows).
//! - `sent`: a frame-end signal's value is set by the lane as soon as it has
//!   sent the frame (everything before the signal is on the host queue). The
//!   signal still goes behind the flights, as before, and its landing point
//!   is only counted.
//! - `sent1`: as `sent`, but a frame-end value of the lane's frame f is told
//!   only once no frame-end signal of a frame before f is still short of its
//!   landing point; one that is waits and is told by the relay when the last
//!   of those lands. At most one frame of card work is untold.
//!
//! With `sent` and `sent1` a fence is never lowered by a signal of ours set
//! when the card is done ([`set`], [`landed`]): the frame's other signals
//! have lower values and land after the frame-end value was told.
//!
//! Round 25, `VICTORY_FRAME_END_SPACE=<percent>` (unset or 0: off, as before;
//! about 70 to 95; only with `landed`): frame-end values are told no sooner
//! than `percent` of half the title's two-frame cycle after the one before
//! was told, so the title's two interleaved frame loops do not bunch up into
//! pairs of frames made at once (52 ms and 17 ms apart). A value is only
//! ever told later than its landing point, never earlier (`sent` hung the
//! device: the title reuses memory the card has not read yet). A value
//! held is set by a thread of ours (`victory-pace`, [`Pace`]), and every
//! fence signal that lands or is set by the lane or the title's thread
//! while one is held waits behind it, in order. See [`pacing`].

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

use crate::object::This;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Landed,
    Sent,
    Sent1,
}

/// `VICTORY_FRAME_END_FENCE`: `landed`, `sent` or `sent1`; anything else
/// (and unset) is `landed`. `None`: a value not known.
fn mode_of(value: Option<&str>) -> Option<Mode> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("landed") => Some(Mode::Landed),
        Some("sent") => Some(Mode::Sent),
        Some("sent1") => Some(Mode::Sent1),
        Some(_) => None,
    }
}

/// [`MODE`] before the variable was read.
const UNREAD: u8 = u8::MAX;
static MODE: AtomicU8 = AtomicU8::new(UNREAD);

#[inline(always)]
pub(crate) fn mode() -> Mode {
    match MODE.load(Relaxed) {
        0 => Mode::Landed,
        1 => Mode::Sent,
        2 => Mode::Sent1,
        _ => read_mode(),
    }
}

#[cold]
#[inline(never)]
fn read_mode() -> Mode {
    let raw = std::env::var("VICTORY_FRAME_END_FENCE").ok();
    let m = mode_of(raw.as_deref());
    let code = match m {
        Some(Mode::Sent) => 1,
        Some(Mode::Sent1) => 2,
        _ => 0,
    };
    if MODE.compare_exchange(UNREAD, code, Relaxed, Relaxed).is_ok() {
        match m {
            Some(Mode::Landed) => tracing::info!(
                "the title's frame-end fence is told when the relay has landed the frame, as before (VICTORY_FRAME_END_FENCE=landed)"
            ),
            Some(Mode::Sent) => tracing::info!(
                "the title's frame-end fence is told when the lane has sent the frame, not when it has landed (VICTORY_FRAME_END_FENCE=sent)"
            ),
            Some(Mode::Sent1) => tracing::info!(
                "the title's frame-end fence is told when the lane has sent the frame, but not before the frame-end of the frame before has landed (VICTORY_FRAME_END_FENCE=sent1)"
            ),
            None => tracing::warn!(
                value = ?raw,
                "VICTORY_FRAME_END_FENCE is landed, sent or sent1: the frame-end fence is told when the frame has landed, as before"
            ),
        }
    }
    match MODE.load(Relaxed) {
        1 => Mode::Sent,
        2 => Mode::Sent1,
        _ => Mode::Landed,
    }
}

/// Whether a frame-end value may be told before its landing point.
#[inline(always)]
fn early() -> bool {
    mode() != Mode::Landed
}

/// Whether frame-end signals are looked for: the switch, the spacing
/// ([`pacing`]), or the stages (`VICTORY_SUBMIT_STAGES`). Off, one relaxed
/// load each.
#[inline(always)]
pub(crate) fn watched() -> bool {
    early() || pacing() || crate::stages::on()
}

/// `VICTORY_FRAME_END_SPACE`: a percent from 1 to 100; `None` (off) for
/// unset, 0 and anything else.
fn space_of(value: Option<&str>) -> Option<u8> {
    value?.trim().parse::<u8>().ok().filter(|p| (1..=100).contains(p))
}

/// [`SPACE`] before the variable was read; 0 is off.
static SPACE: AtomicU8 = AtomicU8::new(UNREAD);

/// The percent of [`pacing`], 0 when off.
#[inline(always)]
fn space() -> u8 {
    match SPACE.load(Relaxed) {
        UNREAD => read_space(),
        p => p,
    }
}

#[cold]
#[inline(never)]
fn read_space() -> u8 {
    let raw = std::env::var("VICTORY_FRAME_END_SPACE").ok();
    let asked = space_of(raw.as_deref());
    // (Only with `landed`: the frame-end values are told at their landing
    // points, which spacing only ever puts later.)
    let p = if mode() == Mode::Landed { asked.unwrap_or(0) } else { 0 };
    if SPACE.compare_exchange(UNREAD, p, Relaxed, Relaxed).is_ok() {
        if p > 0 {
            tracing::info!(
                percent = p,
                "frame-end values are told no sooner than this share of half the title's two-frame cycle after the one before, never before they land (VICTORY_FRAME_END_SPACE)"
            );
        } else if asked.is_some() {
            tracing::warn!("VICTORY_FRAME_END_SPACE works only with VICTORY_FRAME_END_FENCE=landed: off");
        } else if raw.as_deref().is_some_and(|v| !v.trim().is_empty() && v.trim() != "0") {
            tracing::warn!(value = ?raw, "VICTORY_FRAME_END_SPACE is a percent from 1 to 100: off");
        }
    }
    SPACE.load(Relaxed)
}

/// Whether frame-end values are spaced (`VICTORY_FRAME_END_SPACE`, with
/// `landed`): a frame-end value whose landing comes sooner than the spacing
/// after the one told before is held and told by the pacer thread at the
/// spacing; every fence signal set by the relay, a settle, the lane or the
/// title's thread while something is held waits behind it ([`Pace`]).
#[inline(always)]
pub(crate) fn pacing() -> bool {
    space() != 0
}

/// What the lane did last, as far as telling a frame-end signal goes: a
/// signal done alone is one if a present came before it with no submission
/// between them.
#[derive(Default, Debug)]
struct Seen {
    after_present: bool,
    /// The lane's presents so far: the frame a frame-end signal ends.
    frame: u64,
    /// Frame-end signals since the present.
    since: u64,
}

impl Seen {
    fn present(&mut self) {
        self.after_present = true;
        self.frame += 1;
        self.since = 0;
    }

    /// A submission (alone, or parts joined). Whether a present came right
    /// before it.
    fn submission(&mut self) -> bool {
        std::mem::replace(&mut self.after_present, false)
    }

    /// A signal done alone: if it ends a frame, the frame and how many
    /// frame-end signals came before it since the present.
    fn signal(&mut self) -> Option<(u64, u64)> {
        if !self.after_present {
            return None;
        }
        self.since += 1;
        Some((self.frame, self.since - 1))
    }
}

/// The lane's [`Seen`] (only the lane changes it; the title's thread that
/// signals reads it for a count).
static SEEN: Mutex<Seen> = Mutex::new(Seen { after_present: false, frame: 0, since: 0 });

fn seen() -> std::sync::MutexGuard<'static, Seen> {
    SEEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A frame-end signal on its way to its landing point.
#[derive(Debug)]
struct Marker {
    fence: usize,
    value: u64,
    frame: u64,
    /// When its value was told before the landing point (us), if it was.
    told: Option<u64>,
}

/// A frame-end value of `sent1` not told yet: the frame before has not
/// landed. Since when (us).
#[derive(Debug)]
struct Held {
    fence: usize,
    value: u64,
    frame: u64,
    since: u64,
}

/// What a landing found: whether the signal was a frame-end one (with how
/// long before its value had been told, us, if it had been), the frame-end
/// signals ahead of it that were never seen landing, and the values now free
/// to be told (fence, value, us they waited).
#[derive(Default, Debug, PartialEq)]
struct Landing {
    marker: Option<Option<u64>>,
    lost: u64,
    free: Vec<(usize, u64, u64)>,
    /// The frame of the marker, if there was one.
    frame: u64,
}

/// The frame-end signals between the lane and their landing points.
///
/// The invariant of `sent1`: a value of frame f is told only while no
/// marker of a frame before f is in `markers`, that is once every
/// frame-end signal of the frames before has reached its landing point.
/// A marker is put in before its signal goes behind the flights and taken
/// out when that signal lands, in the line's order (landings are in order).
#[derive(Default, Debug)]
struct Gate {
    markers: VecDeque<Marker>,
    held: VecDeque<Held>,
}

/// The most markers kept (a frame has one or two): more means landings are
/// not seen, and the oldest are given up.
const MARKERS_MOST: usize = 64;

impl Gate {
    /// The lane sent a frame-end signal of `frame` at `now` (us): whether its
    /// value is told now. With `Landed` never; `Sent` always; `Sent1` if no
    /// frame-end signal of a frame before has its landing point ahead.
    fn release(&mut self, fence: usize, value: u64, frame: u64, now: u64, mode: Mode) -> (bool, u64) {
        let mut lost = 0;
        while self.markers.len() >= MARKERS_MOST {
            self.markers.pop_front();
            lost += 1;
        }
        let tell = match mode {
            Mode::Landed => false,
            Mode::Sent => true,
            Mode::Sent1 => !self.markers.iter().any(|m| m.frame < frame),
        };
        self.markers.push_back(Marker { fence, value, frame, told: tell.then_some(now) });
        if mode == Mode::Sent1 && !tell {
            self.held.push_back(Held { fence, value, frame, since: now });
        }
        (tell, lost)
    }

    /// A signal reached its landing point at `now` (us).
    fn landed(&mut self, fence: usize, value: u64, now: u64) -> Landing {
        let mut out = Landing::default();
        let Some(at) = self.markers.iter().position(|m| m.fence == fence && m.value == value) else {
            return out;
        };
        // (Those ahead landed before it, unseen.)
        out.lost = at as u64;
        self.markers.drain(..at);
        let Some(marker) = self.markers.pop_front() else {
            return out;
        };
        out.marker = Some(marker.told.map(|t| now.saturating_sub(t)));
        out.frame = marker.frame;
        // A held value whose own signal landed was set by that landing.
        self.held.retain(|h| self.markers.iter().any(|m| m.fence == h.fence && m.value == h.value && m.frame == h.frame));
        // Those with no frame before theirs left ahead are told now.
        let markers = &mut self.markers;
        let mut kept = VecDeque::new();
        for h in self.held.drain(..) {
            if markers.iter().any(|m| m.frame < h.frame) {
                kept.push_back(h);
                continue;
            }
            if let Some(m) = markers.iter_mut().find(|m| m.fence == h.fence && m.value == h.value && m.frame == h.frame) {
                m.told = Some(now);
            }
            out.free.push((h.fence, h.value, now.saturating_sub(h.since)));
        }
        self.held = kept;
        out
    }
}

/// See [`Gate`]. Taken by the lane (in a job, with no lock of the line's),
/// by the relay and by settles (at a signal's landing, with no lock of the
/// line of flights; a settle holds the submission lock). Under it only a
/// fence's own lock of its waiters is taken (and counters): it is never
/// held while the line's lock, the line of flights or anything else is
/// taken, so it adds no order between them.
///
/// [`PACE`] (`VICTORY_FRAME_END_SPACE`) is a leaf beside it: taken by the
/// relay, settles and the lane after they let go of this one (never under
/// it, and this one never under it), by the title's thread and the lane
/// under the line's lock ([`set`], from `LANE.push_behind`'s closure), and
/// by the pacer thread. Under it only a fence's own lock of its waiters is
/// taken (a fence set at once while nothing is held, so that nothing held
/// can be set between the look and the set) and counters. The pacer holds
/// it neither while it waits nor while it sets a fence (it marks the set
/// under way instead, [`Pace::setting`]), and wakes the line only after it
/// let go of it.
static GATE: Mutex<Gate> = Mutex::new(Gate { markers: VecDeque::new(), held: VecDeque::new() });

fn gate() -> std::sync::MutexGuard<'static, Gate> {
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Microseconds since the first asking.
fn now_us() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// Since the last line: the lane's presents; frame-end signals; of them the
/// second or later after one present; on another fence than the one before;
/// told before their landing point; leads of those landed (count, sum us,
/// most us); late signals left out for they would have lowered a fence;
/// `sent1` values that waited for the frame before (count, sum us, most us);
/// frame-end signals with nothing in the air at the send; signals given at
/// the title's call while the lane's last job was a present; submissions
/// joined with signals right after a present; markers lost.
static STATS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
const S_PRESENTS: usize = 0;
const S_SIGNALS: usize = 1;
const S_LATER: usize = 2;
const S_OTHER_FENCE: usize = 3;
const S_EARLY: usize = 4;
const S_LEADS: usize = 5;
const S_LEAD_US: usize = 6;
const S_LEAD_MOST: usize = 7;
const S_LOWERED: usize = 8;
const S_HELD: usize = 9;
const S_HELD_US: usize = 10;
const S_HELD_MOST: usize = 11;
const S_NOW: usize = 12;
const S_AT_CALL: usize = 13;
const S_FOLDED: usize = 14;
const S_LOST: usize = 15;
/// The last frame-end signal's fence and value.
static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The lane did a present (at the end of its job). With [`watched`].
pub(crate) fn lane_present() {
    seen().present();
    STATS[S_PRESENTS].fetch_add(1, Relaxed);
}

/// The lane begins a submission; `signals`: parts joined with signals
/// taken along. With [`watched`]. A signal taken along with a submission is
/// never a frame-end one: it is not done alone. (In the lane a signal behind
/// a present is only taken along by another queue's wait,
/// `VICTORY_JOIN_BORROW=1`, off by default: counted here.)
pub(crate) fn lane_submission(signals: bool) {
    if seen().submission() && signals {
        STATS[S_FOLDED].fetch_add(1, Relaxed);
    }
}

/// The lane does a signal alone, `fence` to `value`: whether it was a
/// frame-end one, in which case everything is done here (it is told now or
/// later, and goes behind the flights as before); else the caller does it as
/// before. With [`watched`].
pub(crate) fn lane_signal(fence: usize, value: u64) -> bool {
    let Some((frame, nth)) = seen().signal() else {
        return false;
    };
    STATS[S_SIGNALS].fetch_add(1, Relaxed);
    STATS[S_LATER].fetch_add(u64::from(nth > 0), Relaxed);
    if LAST[0].swap(fence as u64, Relaxed) != fence as u64 {
        STATS[S_OTHER_FENCE].fetch_add(1, Relaxed);
    }
    LAST[1].store(value, Relaxed);
    crate::stages::frame_end_seen();
    let mode = mode();
    {
        let mut gate = gate();
        let (tell, lost) = gate.release(fence, value, frame, now_us(), mode);
        STATS[S_LOST].fetch_add(lost, Relaxed);
        if tell {
            let _ = crate::fence::raise(fence as This, value);
            STATS[S_EARLY].fetch_add(1, Relaxed);
            crate::stages::frame_end_set(true);
        } else if mode == Mode::Sent1 {
            STATS[S_HELD].fetch_add(1, Relaxed);
        }
    }
    // (Its marker is in the gate before the signal can land.)
    if !crate::host::late_signal(fence, value) {
        // Nothing in the air: its landing point is now; the lane sets it, as
        // without the switch.
        STATS[S_NOW].fetch_add(1, Relaxed);
        landed(fence, value);
    }
    true
}

/// A signal given at the title's call, the queue having nothing in the line:
/// counted if the lane's last job was a present (it may have been a
/// frame-end one, not looked for here). With [`watched`].
pub(crate) fn at_call() {
    if seen().after_present {
        STATS[S_AT_CALL].fetch_add(1, Relaxed);
    }
}

/// A fence signal set now by the lane or at a title's call, not behind
/// flights: as before, but with `sent` and `sent1` never lowering the fence,
/// and with spacing ([`pacing`]) behind any value held, in order.
#[inline(always)]
pub(crate) fn set(fence: usize, value: u64) {
    if early() {
        if let Err(was) = crate::fence::raise(fence as This, value)
            && was > value
        {
            STATS[S_LOWERED].fetch_add(1, Relaxed);
        }
    } else if pacing() {
        arrive(fence, value, None, now_us());
    } else {
        crate::fence::set(fence as This, value);
    }
}

/// A fence signal reached its landing point (the relay, a settle, or the
/// lane with nothing in the air): set as before, but with `sent` and `sent1`
/// never lowering the fence; a frame-end one's marker is taken out, and with
/// `sent1` the values it held back are told. With [`watched`].
pub(crate) fn landed(fence: usize, value: u64) {
    let mode = mode();
    if pacing() {
        // (Only with `landed`.) Whether it is a frame-end signal first, then
        // set at once or held, or behind what is held.
        let now = now_us();
        let landing = gate().landed(fence, value, now);
        STATS[S_LOST].fetch_add(landing.lost, Relaxed);
        arrive(fence, value, landing.marker.map(|_| landing.frame), now);
        return;
    }
    let lowered = match mode {
        Mode::Landed => {
            crate::fence::set(fence as This, value);
            false
        }
        _ => matches!(crate::fence::raise(fence as This, value), Err(was) if was > value),
    };
    let mut gate = gate();
    let now = now_us();
    let landing = gate.landed(fence, value, now);
    for &(fence, value, waited) in &landing.free {
        let _ = crate::fence::raise(fence as This, value);
        crate::stages::frame_end_set(true);
        STATS[S_EARLY].fetch_add(1, Relaxed);
        STATS[S_HELD_US].fetch_add(waited, Relaxed);
        STATS[S_HELD_MOST].fetch_max(waited, Relaxed);
    }
    drop(gate);
    STATS[S_LOST].fetch_add(landing.lost, Relaxed);
    // With `landed` and no spacing: the cycle and the gaps between the
    // frame-end values told, for the line (measured only; set above).
    if mode == Mode::Landed && landing.marker.is_some() {
        let mut pace = pace();
        if pace.cycle_seen(landing.frame, now) {
            pace.told(now);
        }
    }
    match landing.marker {
        // A frame-end value told at its landing point (`landed`, or held).
        Some(None) => crate::stages::frame_end_set(false),
        Some(Some(lead)) => {
            STATS[S_LEADS].fetch_add(1, Relaxed);
            STATS[S_LEAD_US].fetch_add(lead, Relaxed);
            STATS[S_LEAD_MOST].fetch_max(lead, Relaxed);
        }
        None => {
            if lowered {
                STATS[S_LOWERED].fetch_add(1, Relaxed);
            }
        }
    }
}

// Spacing (`VICTORY_FRAME_END_SPACE`, [`pacing`]).

/// Two-frame cycles longer than this are not counted (pauses, loading), us.
const CYCLE_MOST_US: u64 = 250_000;
/// Cycles counted before any value is held.
const CYCLES_FIRST: u32 = 16;
/// The most a value is held past its landing point, us.
const HOLD_MOST_US: u64 = 30_000;
/// A value waiting longer than this past its landing point (the pacer did
/// not run: should not happen): everything waiting is set at once, us.
const STALL_US: u64 = 100_000;

/// A fence signal waiting in [`Pace::queue`].
#[derive(Debug, Clone, Copy, PartialEq)]
struct Waiting {
    fence: usize,
    value: u64,
    /// A frame-end signal: its frame; and whether it is the first of its
    /// frame, which alone is spaced (a second one of the same frame follows
    /// in order).
    frame_end: Option<u64>,
    paced: bool,
    /// Its landing point (or when it was set by the lane or the title's
    /// thread), us; and when it is told, once that is known.
    landed: u64,
    at: Option<u64>,
}

/// What the pacer does next ([`Pace::next`]).
#[derive(Debug, PartialEq)]
enum Next {
    /// Nothing waits.
    Idle,
    /// The first waits until then (us).
    Wait(u64),
    /// The first is set now (taken out; [`Pace::setting`] marks it).
    Set(Waiting),
}

/// The spacing's state: the title's two-frame cycle, when the last
/// frame-end value was told, and the signals waiting behind a held one, in
/// the order they came. A signal waits if anything waits or is being set;
/// else it is set at once, unless it is a frame-end value that comes sooner
/// than the spacing ([`tell_at`]).
#[derive(Default, Debug)]
struct Pace {
    /// The landing points of the first frame-end signal of the last frames:
    /// (frame, us).
    landings: VecDeque<(u64, u64)>,
    /// The two-frame cycle, us: an average of `landing(N) - landing(N-2)`
    /// that moves an eighth of the way to each new one; and the cycles
    /// counted in it.
    cycle: f64,
    cycles: u32,
    /// When the last spaced frame-end value was told, us.
    last_told: Option<u64>,
    queue: VecDeque<Waiting>,
    /// The pacer sets one taken out of the queue now, without the lock:
    /// what comes meanwhile waits behind it.
    setting: bool,
}

impl Pace {
    /// A frame-end signal of `frame` landed at `now`: whether it is the first
    /// of its frame, which then counts toward the cycle.
    fn cycle_seen(&mut self, frame: u64, now: u64) -> bool {
        if self.landings.iter().any(|&(f, _)| f == frame) {
            return false;
        }
        if let Some(&(_, before)) = self.landings.iter().find(|&&(f, _)| f + 2 == frame) {
            let d = now.saturating_sub(before);
            if d > 0 && d <= CYCLE_MOST_US {
                let d = d as f64;
                self.cycle = if self.cycles == 0 { d } else { self.cycle + (d - self.cycle) / 8.0 };
                self.cycles = self.cycles.saturating_add(1);
            }
        }
        self.landings.push_back((frame, now));
        while self.landings.len() > 4 {
            self.landings.pop_front();
        }
        true
    }

    /// The cycle, once enough were counted, us.
    fn cycle_now(&self) -> Option<f64> {
        (self.cycles >= CYCLES_FIRST).then_some(self.cycle)
    }

    /// A spaced frame-end value was told at `now`: the gap from the one
    /// before, for the line.
    fn told(&mut self, now: u64) {
        if let Some(last) = self.last_told
            && let Some(p) = self.cycle_now()
        {
            PACE_STATS[P_GAPS].fetch_add(1, Relaxed);
            if (now.saturating_sub(last) as f64) < 0.6 * p / 2.0 {
                PACE_STATS[P_SHORT].fetch_add(1, Relaxed);
            }
        }
        self.last_told = Some(now);
    }

    /// A signal came at `now`: `true` if it is set now (by the caller, under
    /// the lock), else it waits in the queue.
    fn arrive(&mut self, w: Waiting, now: u64, percent: u8) -> bool {
        if self.queue.is_empty() && !self.setting {
            let at = if w.paced { tell_at(self.last_told, now, w.landed, self.cycle_now(), percent) } else { None };
            let Some(at) = at else {
                return true;
            };
            self.queue.push_back(Waiting { at: Some(at), ..w });
            return false;
        }
        self.queue.push_back(w);
        false
    }

    /// The pacer's next step at `now`.
    fn next(&mut self, now: u64, percent: u8) -> Next {
        let (last_told, cycle) = (self.last_told, self.cycle_now());
        let Some(head) = self.queue.front_mut() else {
            return Next::Idle;
        };
        if head.at.is_none() && head.paced {
            // (Spaced from the one told last, which may have been released
            // just now; at once if that is past.)
            head.at = Some(tell_at(last_told, now, head.landed, cycle, percent).unwrap_or(now));
        }
        let at = head.at;
        match at {
            Some(at) if now < at => Next::Wait(at),
            _ => {
                let w = self.queue.pop_front().expect("a first one");
                self.setting = true;
                Next::Set(w)
            }
        }
    }

    /// Everything waiting, taken out, if the first has waited past
    /// [`STALL_US`] and the pacer is not setting one now.
    fn stalled(&mut self, now: u64) -> Option<VecDeque<Waiting>> {
        let head = self.queue.front()?;
        (!self.setting && now.saturating_sub(head.landed) > STALL_US).then(|| std::mem::take(&mut self.queue))
    }
}

/// When a spaced frame-end value that landed at `landed` is told, seen at
/// `now`: `None` now, else at the time returned (us). No sooner than
/// `percent` of half the cycle after the last one told, and never held more
/// than [`HOLD_MOST_US`] past its landing point; at once while the cycle is
/// not known yet or nothing was told before.
fn tell_at(last_told: Option<u64>, now: u64, landed: u64, cycle: Option<f64>, percent: u8) -> Option<u64> {
    let (Some(last), Some(p)) = (last_told, cycle) else {
        return None;
    };
    let earliest = last.saturating_add((p / 2.0 * f64::from(percent) / 100.0) as u64);
    let at = earliest.min(landed.saturating_add(HOLD_MOST_US));
    (now < at).then_some(at)
}

static PACE: Mutex<Pace> = Mutex::new(Pace {
    landings: VecDeque::new(),
    cycle: 0.0,
    cycles: 0,
    last_told: None,
    queue: VecDeque::new(),
    setting: false,
});
/// The pacer waits on it for something to wait in the queue.
static PACE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// See [`GATE`] for where it stands among the locks.
fn pace() -> std::sync::MutexGuard<'static, Pace> {
    PACE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Since the last line: frame-end values the pacer told (held, or behind
/// one held), the microseconds past their landing points (sum, most), the
/// signals waiting behind each as it was told (sum), other signals that
/// waited, gaps between spaced values told while the cycle is known and of
/// them those under 60 % of half the cycle, and stalls.
static PACE_STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const P_HOLDS: usize = 0;
const P_HOLD_US: usize = 1;
const P_HOLD_MOST: usize = 2;
const P_BEHIND: usize = 3;
const P_PLAIN: usize = 4;
const P_GAPS: usize = 5;
const P_SHORT: usize = 6;
const P_STALLS: usize = 7;

/// Sets a signal that waited or comes now.
fn set_waiting(w: &Waiting) {
    crate::fence::set(w.fence as This, w.value);
    if w.frame_end.is_some() {
        crate::stages::frame_end_set(false);
    }
}

/// Everything that waited past [`STALL_US`] was set at once (`n` of them).
fn stall_warn(n: usize) {
    PACE_STATS[P_STALLS].fetch_add(1, Relaxed);
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(n, "a frame-end value waited over 100 ms to be told: everything waiting was set at once (VICTORY_FRAME_END_SPACE)")
    });
}

/// A fence signal to set with spacing on, at `now` (us): a frame-end one
/// (its frame) at its landing point, or another at its landing point or
/// set by the lane or the title's thread. Set at once under [`PACE`] if
/// nothing waits, else it waits in order; a frame-end one that comes sooner
/// than the spacing waits for the pacer.
fn arrive(fence: usize, value: u64, frame_end: Option<u64>, now: u64) {
    if !pacer_up() {
        crate::fence::set(fence as This, value);
        return;
    }
    let mut pace = pace();
    // (The pacer did not run: should not happen.)
    if let Some(all) = pace.stalled(now) {
        for w in &all {
            set_waiting(w);
        }
        stall_warn(all.len());
    }
    let paced = frame_end.is_some_and(|f| pace.cycle_seen(f, now));
    let w = Waiting { fence, value, frame_end, paced, landed: now, at: None };
    if pace.arrive(w, now, space()) {
        set_waiting(&w);
        if paced {
            pace.told(now);
        }
        return;
    }
    if frame_end.is_none() {
        PACE_STATS[P_PLAIN].fetch_add(1, Relaxed);
    }
    drop(pace);
    PACE_MOVED.notify_one();
}

/// The pacer thread, made at the first use; `false` (and spacing given up)
/// if it could not be.
fn pacer_up() -> bool {
    static UP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *UP.get_or_init(|| match std::thread::Builder::new().name("victory-pace".into()).spawn(pacer) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "no thread to tell frame-end values later: VICTORY_FRAME_END_SPACE is off");
            false
        }
    })
}

/// The pacer: tells what waits in [`PACE`], in order, each at its time.
fn pacer() {
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
        // SAFETY: this thread's pseudo handle.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    }
    let timer = Timer::new();
    let percent = space();
    loop {
        let mut pace = pace();
        let now = now_us();
        if let Some(all) = pace.stalled(now) {
            pace.setting = true;
            drop(pace);
            for w in &all {
                set_waiting(w);
            }
            pace = self::pace();
            pace.setting = false;
            drop(pace);
            stall_warn(all.len());
            crate::queue::line_moved();
            continue;
        }
        match pace.next(now, percent) {
            Next::Idle => {
                // (Woken when something comes to wait.)
                drop(PACE_MOVED.wait(pace).unwrap_or_else(|e| e.into_inner()));
            }
            Next::Wait(at) => {
                drop(pace);
                timer.wait_until(at);
            }
            Next::Set(w) => {
                let behind = pace.queue.len() as u64;
                drop(pace);
                set_waiting(&w);
                let told = now_us();
                let mut pace = self::pace();
                pace.setting = false;
                if w.paced {
                    pace.told(told);
                }
                drop(pace);
                if w.frame_end.is_some() {
                    let held = told.saturating_sub(w.landed);
                    PACE_STATS[P_HOLDS].fetch_add(1, Relaxed);
                    PACE_STATS[P_HOLD_US].fetch_add(held, Relaxed);
                    PACE_STATS[P_HOLD_MOST].fetch_max(held, Relaxed);
                    PACE_STATS[P_BEHIND].fetch_add(behind, Relaxed);
                }
                // The line may stand at a wait for it.
                crate::queue::line_moved();
            }
        }
    }
}

/// How the pacer waits: a high-resolution waitable timer, or (without one)
/// a sleep to about a millisecond before and a spin for the rest. (The
/// pacer's own, made and used on its thread.)
struct Timer(windows_sys::Win32::Foundation::HANDLE);

impl Timer {
    fn new() -> Self {
        use windows_sys::Win32::System::Threading::{CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS};
        // SAFETY: an unnamed timer with default security.
        let handle = unsafe {
            CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS)
        };
        Timer(handle)
    }

    /// Until `at` (us, [`now_us`]).
    fn wait_until(&self, at: u64) {
        loop {
            let now = now_us();
            if now >= at {
                return;
            }
            let left = at - now;
            if !self.0.is_null() {
                use windows_sys::Win32::System::Threading::{INFINITE, SetWaitableTimer, WaitForSingleObject};
                // (Relative, in 100 ns.)
                let due = -((left * 10) as i64);
                // SAFETY: our timer; no completion routine.
                if unsafe { SetWaitableTimer(self.0, &due, 0, None, std::ptr::null(), 0) } != 0 {
                    // SAFETY: our timer.
                    unsafe { WaitForSingleObject(self.0, INFINITE) };
                    continue;
                }
            }
            if left > 1_500 {
                std::thread::sleep(std::time::Duration::from_micros(left - 1_000));
            } else {
                std::hint::spin_loop();
            }
        }
    }
}

/// For the frame-end line: the spacing's part, per title frame (`presents`).
fn pace_line(presents: f64) -> String {
    let s: Vec<u64> = PACE_STATS.iter().map(|s| s.swap(0, Relaxed)).collect();
    let (cycle, cycles) = {
        let pace = pace();
        (pace.cycle, pace.cycles)
    };
    let ms = |us: u64| us as f64 / 1000.0;
    let space = space();
    format!(
        "spacing (VICTORY_FRAME_END_SPACE={}): the two-frame cycle P {:.1} ms ({} counted{}); gaps between the frame-end values told (the first of each frame) under 60 % of P/2: {} of {} ({:.0} %); \
         told by the pacer {:.2} (held, or behind one held), {:.2} ms past their landing on average, {:.2} ms at most, {:.2} signals waiting behind each on average; other signals that waited {:.2}; stalls {}",
        if space == 0 { "off".to_string() } else { format!("{space}") },
        cycle / 1000.0,
        cycles,
        if cycles < CYCLES_FIRST { ", not yet spacing" } else { "" },
        s[P_SHORT],
        s[P_GAPS],
        if s[P_GAPS] == 0 { 0.0 } else { 100.0 * s[P_SHORT] as f64 / s[P_GAPS] as f64 },
        s[P_HOLDS] as f64 / presents,
        if s[P_HOLDS] == 0 { 0.0 } else { ms(s[P_HOLD_US]) / s[P_HOLDS] as f64 },
        ms(s[P_HOLD_MOST]),
        if s[P_HOLDS] == 0 { 0.0 } else { s[P_BEHIND] as f64 / s[P_HOLDS] as f64 },
        s[P_PLAIN] as f64 / presents,
        s[P_STALLS],
    )
}

/// For the frame-rate line (`frames` each second): a line once in about
/// 5 s, with [`watched`].
pub(crate) fn line(frames: f64) {
    if !watched() {
        return;
    }
    static SUM: Mutex<(f64, Option<std::time::Instant>)> = Mutex::new((0.0, None));
    {
        let mut sum = SUM.lock().unwrap_or_else(|e| e.into_inner());
        sum.0 += frames;
        let began = *sum.1.get_or_insert_with(std::time::Instant::now);
        if began.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        *sum = (0.0, Some(std::time::Instant::now()));
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.swap(0, Relaxed)).collect();
    let presents = s[S_PRESENTS].max(1) as f64;
    let ms = |us: u64| us as f64 / 1000.0;
    let mean = |sum: u64, n: u64| if n == 0 { 0.0 } else { ms(sum) / n as f64 };
    let mode = match mode() {
        Mode::Landed => "landed",
        Mode::Sent => "sent",
        Mode::Sent1 => "sent1",
    };
    tracing::info!(
        "frame-end fence (VICTORY_FRAME_END_FENCE={mode}), per title frame ({} presents of the lane): {:.2} frame-end signals \
         (a signal done alone after a present with no submission between; {:.2} the second or later after one present, {:.2} on \
         another fence than the one before; the last fence {:#x} value {}); {:.2} told before their landing point, by {:.2} ms \
         on average and {:.2} ms at most (of {} landed); {:.2} late signals left out for they would have lowered a fence; \
         sent1: {:.2} waited for the frame before, {:.2} ms on average, {:.2} ms at most; {:.2} with nothing in the air at the \
         send; signals given at the title's call after a present {:.2}; submissions joined with signals right after a present \
         {:.2}; frame-end landings not seen {}; {}",
        s[S_PRESENTS],
        s[S_SIGNALS] as f64 / presents,
        s[S_LATER] as f64 / presents,
        s[S_OTHER_FENCE] as f64 / presents,
        LAST[0].load(Relaxed),
        LAST[1].load(Relaxed),
        s[S_EARLY] as f64 / presents,
        mean(s[S_LEAD_US], s[S_LEADS]),
        ms(s[S_LEAD_MOST]),
        s[S_LEADS],
        s[S_LOWERED] as f64 / presents,
        s[S_HELD] as f64 / presents,
        mean(s[S_HELD_US], s[S_HELD]),
        ms(s[S_HELD_MOST]),
        s[S_NOW] as f64 / presents,
        s[S_AT_CALL] as f64 / presents,
        s[S_FOLDED] as f64 / presents,
        s[S_LOST],
        pace_line(presents),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_landed_sent_or_sent1() {
        assert_eq!(mode_of(None), Some(Mode::Landed));
        assert_eq!(mode_of(Some("")), Some(Mode::Landed));
        assert_eq!(mode_of(Some("landed")), Some(Mode::Landed));
        assert_eq!(mode_of(Some(" sent ")), Some(Mode::Sent));
        assert_eq!(mode_of(Some("SENT1")), Some(Mode::Sent1));
        assert_eq!(mode_of(Some("1")), None);
        assert_eq!(mode_of(Some("sent2")), None);
    }

    /// Only a signal done alone after a present, with no submission
    /// between, ends a frame; waits between do not matter.
    #[test]
    fn a_signal_after_a_present_ends_the_frame() {
        let mut s = Seen::default();
        assert_eq!(s.signal(), None, "before any present");
        assert!(!s.submission());
        assert_eq!(s.signal(), None, "behind a submission");
        s.present();
        assert_eq!(s.signal(), Some((1, 0)));
        assert_eq!(s.signal(), Some((1, 1)), "a second one after the same present");
        assert!(s.submission(), "a present came right before");
        assert_eq!(s.signal(), None, "a signal of the next frame's");
        s.present();
        assert!(s.submission());
        assert_eq!(s.signal(), None, "a submission between");
        s.present();
        s.present();
        assert_eq!(s.signal(), Some((4, 0)));
    }

    /// `landed` tells nothing early; `sent` everything; markers come out at
    /// their landings with how long before their value was told.
    #[test]
    fn landed_and_sent() {
        let mut g = Gate::default();
        assert_eq!(g.release(0xf, 10, 1, 100, Mode::Landed), (false, 0));
        let l = g.landed(0xf, 10, 150);
        assert_eq!(l.marker, Some(None));
        assert!(g.markers.is_empty() && g.held.is_empty());
        assert_eq!(g.release(0xf, 20, 2, 200, Mode::Sent), (true, 0));
        assert_eq!(g.release(0xf, 30, 3, 230, Mode::Sent), (true, 0));
        assert!(g.held.is_empty());
        // Another signal of the fence: no marker.
        assert_eq!(g.landed(0xf, 15, 240), Landing::default());
        assert_eq!(g.landed(0xf, 20, 260).marker, Some(Some(60)));
        assert_eq!(g.landed(0xf, 30, 300).marker, Some(Some(70)));
        assert!(g.markers.is_empty());
    }

    /// `sent1`: a frame's value waits while a frame before has its landing
    /// point ahead, and is told when that lands; two of one frame do not
    /// hold each other.
    #[test]
    fn sent1_tells_at_most_one_frame_ahead() {
        let mut g = Gate::default();
        // Frame 1: nothing before, told at once (two of them).
        assert_eq!(g.release(0xa, 10, 1, 0, Mode::Sent1), (true, 0));
        assert_eq!(g.release(0xa, 11, 1, 1, Mode::Sent1), (true, 0));
        // Frame 2 while frame 1 has not landed: held.
        assert_eq!(g.release(0xa, 20, 2, 5, Mode::Sent1), (false, 0));
        // Frame 3 is held too (frames 1 and 2 ahead).
        assert_eq!(g.release(0xa, 30, 3, 8, Mode::Sent1), (false, 0));
        assert_eq!(g.held.len(), 2);
        // The first of frame 1 lands: the second is still ahead.
        let l = g.landed(0xa, 10, 20);
        assert_eq!(l.marker, Some(Some(20)));
        assert!(l.free.is_empty());
        // The second lands: frame 2 is told (waited 25 - 5), frame 3 not.
        let l = g.landed(0xa, 11, 25);
        assert_eq!(l.free, vec![(0xa, 20, 20)]);
        assert_eq!(g.held.len(), 1);
        // Frame 2 lands: frame 3 told; its own landing then counts the lead.
        let l = g.landed(0xa, 20, 40);
        assert_eq!(l.marker, Some(Some(15)));
        assert_eq!(l.free, vec![(0xa, 30, 32)]);
        assert_eq!(g.landed(0xa, 30, 50).marker, Some(Some(10)));
        assert!(g.markers.is_empty() && g.held.is_empty());
        // Now frame 4 has nothing ahead: told at once.
        assert_eq!(g.release(0xa, 40, 4, 60, Mode::Sent1), (true, 0));
    }

    /// A held value whose own signal lands first (a landing of the frame
    /// before never seen) is set by that landing, not told twice.
    #[test]
    fn sent1_a_landing_not_seen() {
        let mut g = Gate::default();
        assert!(g.release(0xa, 10, 1, 0, Mode::Sent1).0);
        assert!(!g.release(0xa, 20, 2, 5, Mode::Sent1).0);
        let l = g.landed(0xa, 20, 9);
        assert_eq!(l.lost, 1);
        assert_eq!(l.marker, Some(None));
        assert!(l.free.is_empty());
        assert!(g.markers.is_empty() && g.held.is_empty());
    }

    #[test]
    fn the_spacing_is_a_percent() {
        assert_eq!(space_of(None), None);
        assert_eq!(space_of(Some("")), None);
        assert_eq!(space_of(Some("0")), None);
        assert_eq!(space_of(Some(" 85 ")), Some(85));
        assert_eq!(space_of(Some("100")), Some(100));
        assert_eq!(space_of(Some("101")), None);
        assert_eq!(space_of(Some("-5")), None);
        assert_eq!(space_of(Some("on")), None);
    }

    /// A frame-end value is told no sooner than the share of half the
    /// cycle after the last one, never more than 30 ms past its landing,
    /// and at once while there is nothing to space it from.
    #[test]
    fn the_spacing_rule() {
        let p = Some(50_000.0);
        // 80 % of 25 ms after 1,000 us: 21,000 us.
        assert_eq!(tell_at(Some(1_000), 5_000, 5_000, p, 80), Some(21_000));
        assert_eq!(tell_at(Some(1_000), 20_999, 5_000, p, 80), Some(21_000));
        assert_eq!(tell_at(Some(1_000), 21_000, 5_000, p, 80), None, "at the time: now");
        assert_eq!(tell_at(Some(1_000), 30_000, 30_000, p, 80), None, "past it: now");
        // The cap: 100 % of 100 ms cycles would hold to 51,000; at most 30 ms
        // past the landing at 2,000.
        assert_eq!(tell_at(Some(1_000), 2_000, 2_000, Some(100_000.0), 100), Some(32_000));
        // No cycle yet, or nothing told yet: now.
        assert_eq!(tell_at(Some(1_000), 2_000, 2_000, None, 80), None);
        assert_eq!(tell_at(None, 2_000, 2_000, p, 80), None);
    }

    /// The cycle counts only the first frame-end signal of a frame, two
    /// frames apart, leaves out gaps over 250 ms, and spaces nothing before
    /// 16 cycles were counted.
    #[test]
    fn the_cycle_leaves_out_pauses() {
        let mut pace = Pace::default();
        let mut t = 0;
        for frame in 1..=18u64 {
            t += 20_000;
            assert!(pace.cycle_seen(frame, t));
            assert!(!pace.cycle_seen(frame, t + 100), "a second one of the same frame");
        }
        // Frames 3 to 18 each two frames after one: 16 cycles of 40 ms.
        assert_eq!(pace.cycles, 16);
        assert_eq!(pace.cycle_now(), Some(40_000.0));
        // A pause: 300 ms to frame 19 and 20 is not counted.
        t += 300_000;
        assert!(pace.cycle_seen(19, t));
        assert!(pace.cycle_seen(20, t + 20_000));
        assert_eq!(pace.cycles, 16);
        assert_eq!(pace.cycle_now(), Some(40_000.0));
        // A longer cycle moves it an eighth of the way.
        assert!(pace.cycle_seen(21, t + 80_000));
        assert_eq!(pace.cycles, 17);
        assert_eq!(pace.cycle_now(), Some(40_000.0 + (80_000.0 - 40_000.0) / 8.0));
        let mut fresh = Pace::default();
        for frame in 1..=17u64 {
            fresh.cycle_seen(frame, frame * 20_000);
        }
        assert_eq!(fresh.cycles, 15);
        assert_eq!(fresh.cycle_now(), None, "not before 16 cycles");
    }

    fn waiting(fence: usize, value: u64, frame_end: Option<u64>, paced: bool, landed: u64) -> Waiting {
        Waiting { fence, value, frame_end, paced, landed, at: None }
    }

    /// A held value and the signals that come after it are set in order,
    /// each later frame-end value spaced from the one released before it.
    #[test]
    fn what_comes_behind_a_held_value_waits_in_order() {
        let mut pace = Pace { cycle: 40_000.0, cycles: 16, last_told: Some(100_000), ..Pace::default() };
        // Nothing waits, and an ordinary signal: set now.
        assert!(pace.arrive(waiting(0xa, 1, None, false, 101_000), 101_000, 80));
        // A frame-end value at 102,000, spaced to 100,000 + 16,000: held.
        assert!(!pace.arrive(waiting(0xf, 10, Some(5), true, 102_000), 102_000, 80));
        // Then everything waits behind it, whatever its fence.
        assert!(!pace.arrive(waiting(0xa, 2, None, false, 103_000), 103_000, 80));
        assert!(!pace.arrive(waiting(0xf, 11, Some(5), false, 104_000), 104_000, 80));
        assert!(!pace.arrive(waiting(0xf, 20, Some(6), true, 105_000), 105_000, 80));
        assert_eq!(pace.next(110_000, 80), Next::Wait(116_000));
        let Next::Set(w) = pace.next(116_000, 80) else { panic!("due") };
        assert_eq!((w.fence, w.value), (0xf, 10));
        // (The pacer marks it being set, and clears that when it is.)
        assert!(pace.setting);
        pace.setting = false;
        pace.told(116_000);
        let Next::Set(w) = pace.next(116_100, 80) else { panic!("an ordinary one is set at once") };
        assert_eq!((w.fence, w.value), (0xa, 2));
        pace.setting = false;
        let Next::Set(w) = pace.next(116_200, 80) else { panic!("a second of the same frame is not spaced") };
        assert_eq!((w.fence, w.value), (0xf, 11));
        pace.setting = false;
        // The next frame's value: spaced from the one released at 116,000
        // (and with longer cycles held no more than 30 ms past its landing
        // at 105,000).
        assert_eq!(pace.next(116_300, 80), Next::Wait(132_000));
        let mut capped = Pace { cycle: 100_000.0, cycles: 16, last_told: Some(116_000), ..Pace::default() };
        capped.queue.push_back(waiting(0xf, 20, Some(6), true, 105_000));
        assert_eq!(capped.next(116_300, 100), Next::Wait(135_000));
        let Next::Set(w) = pace.next(132_000, 80) else { panic!("due") };
        assert_eq!((w.fence, w.value), (0xf, 20));
        pace.setting = false;
        assert_eq!(pace.next(132_100, 80), Next::Idle);
        // A newcomer while one is being set waits behind it.
        pace.setting = true;
        assert!(!pace.arrive(waiting(0xa, 3, None, false, 133_000), 133_000, 80));
        assert_eq!(pace.queue.len(), 1);
    }

    /// A value left waiting past 100 ms (the pacer did not run) is given up
    /// with everything behind it, but not while the pacer sets one.
    #[test]
    fn a_stall_sets_everything() {
        let mut pace = Pace { cycle: 40_000.0, cycles: 16, last_told: Some(0), ..Pace::default() };
        assert!(!pace.arrive(waiting(0xf, 10, Some(1), true, 1_000), 1_000, 90));
        assert!(!pace.arrive(waiting(0xa, 2, None, false, 2_000), 2_000, 90));
        assert_eq!(pace.stalled(100_000), None);
        pace.setting = true;
        assert_eq!(pace.stalled(200_000), None);
        pace.setting = false;
        let all = pace.stalled(101_001).expect("stalled");
        assert_eq!(all.iter().map(|w| w.value).collect::<Vec<_>>(), [10, 2]);
        assert!(pace.queue.is_empty());
    }

    #[test]
    fn markers_do_not_grow_without_end() {
        let mut g = Gate::default();
        for i in 0..MARKERS_MOST as u64 {
            assert_eq!(g.release(0xa, i + 1, i + 1, i, Mode::Sent).1, 0);
        }
        assert_eq!(g.release(0xa, 1000, 1000, 1000, Mode::Sent).1, 1);
        assert_eq!(g.markers.len(), MARKERS_MOST);
    }
}
