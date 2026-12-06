//! The lane's stages frame by frame, the long frames of the pairs apart from
//! the short ones (`VICTORY_SUBMIT_STAGES=1`; off by default; round 21).
//!
//! On the Chapter 3 scene the frames come in pairs of about 55 and 18 ms, and
//! the release frame line leaves 7-10 ms a frame of what the submitting thread
//! ("victory-submit", the lane) does unnamed. With the switch every span of
//! ours ([`crate::timeline::span`], and the few marks made here alone,
//! [`open`]) is timed in a release build too: on each thread, the time inside
//! it less that of the spans inside it ("self"), all of it ("incl") and how
//! often, summed per kind of thread. At each host present ([`frame`], on the
//! lane) what moved since the one before is kept as that frame's, the lane's
//! open spans cut there; every 5 s a thread of its own writes the medians of
//! the long frames (`VICTORY_SUBMIT_STAGES_LONG_MS`, 36) and of the short ones
//! ("lane stages ..." lines), and with `VICTORY_SUBMIT_STAGES_FILE=<path>`
//! every frame to a file (tab separated).
//!
//! `=2` also reads the thread's processor cycles at the outer spans of the lane
//! and the relay (`QueryThreadCycleTime`, a system call each, some hundreds a
//! frame): what a stage spent off a processor was a wait (a lock, an event,
//! the scheduler). `=3` does so on every thread (some thousands a frame).
//!
//! Round 21b, with any of them: each frame's wall timeline in bins of 1 ms
//! (the outermost spans of each kind of thread, and the title's submit calls,
//! presents and frame beginnings; "lane stages, wall timeline" lines, `B`
//! rows in the file). With `=3` also the processor time of each kind of thread
//! in the frame (the threads that ever opened a span, read whole at each
//! present), of the whole process, and the time the processors stood idle.
//! (A span of another thread across a present gives the timeline only what
//! came after it; theirs are short.)
//!
//! Round 24 (`crate::frame_end`): two columns at the end of the `F` rows, the
//! frame-end signals the lane saw in the frame and those of them set before
//! their landing point, and a `B` channel of events, a frame-end fence value
//! set (told to the title) by whichever thread set it.
//!
//! Off, a span costs one relaxed load more than before.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};

/// [`MODE`] before the variable was read.
const UNREAD: u8 = u8::MAX;
/// 0 off, 1 the stages, 2 the stages and the processor time of the lane's and
/// the relay's outer ones, 3 that of every thread's.
static MODE: AtomicU8 = AtomicU8::new(UNREAD);

/// Whether the stages are timed.
#[inline(always)]
pub(crate) fn on() -> bool {
    mode() != 0
}

#[inline(always)]
fn mode() -> u8 {
    match MODE.load(Relaxed) {
        UNREAD => read_mode(),
        m => m,
    }
}

#[cold]
#[inline(never)]
fn read_mode() -> u8 {
    let m = mode_of(std::env::var("VICTORY_SUBMIT_STAGES").ok().as_deref());
    if MODE.compare_exchange(UNREAD, m, Relaxed, Relaxed).is_ok() && m != 0 {
        tracing::info!(
            mode = m,
            long_ms = long_ms(),
            "the lane's stages are timed frame by frame, long frames apart from short ones (VICTORY_SUBMIT_STAGES; \"lane stages\" lines every 5 s)"
        );
    }
    MODE.load(Relaxed)
}

/// `VICTORY_SUBMIT_STAGES`: 1, 2 or 3, else off.
fn mode_of(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        _ => 0,
    }
}

/// A frame this long or longer (ms, present to present on the lane) is a long
/// one (`VICTORY_SUBMIT_STAGES_LONG_MS`, 36: half of a 55 + 18 pair).
fn long_ms() -> f64 {
    static MS: OnceLock<f64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_SUBMIT_STAGES_LONG_MS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|ms| *ms > 0.0)
            .unwrap_or(36.0)
    })
}

/// Kinds of thread, by name.
const CLASSES: usize = 8;
const LANE: usize = 0;
const RELAY: usize = 1;
const SEND: usize = 2;
const LAND: usize = 3;
const WIDE: usize = 4;
const LISTS: usize = 5;
const OURS: usize = 6;
const TITLE: usize = 7;
const CLASS_NAMES: [&str; CLASSES] = [
    "the lane (victory-submit)",
    "the relay (victory-relay)",
    "the send stage (victory-send)",
    "the landing threads (victory-land-*)",
    "the wide threads (victory-wide-*)",
    "the translators (victory-list-*)",
    "other threads of ours",
    "the title's threads",
];

/// The kind of a thread named `name` (threads the title made have none).
fn class_of(name: Option<&str>) -> usize {
    match name {
        None | Some("main") => TITLE,
        Some("victory-submit") => LANE,
        Some("victory-relay") => RELAY,
        Some("victory-send") => SEND,
        Some(n) if n.starts_with("victory-land-") => LAND,
        Some(n) if n.starts_with("victory-wide-") => WIDE,
        Some(n) if n.starts_with("victory-list-") => LISTS,
        Some(_) => OURS,
    }
}

/// Names of spans, each once, in the order first seen.
const NAMES: usize = 320;
static NAMED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// The number of `name` ([`NAMED`]); `None` once there are [`NAMES`].
fn intern(name: &'static str) -> Option<u16> {
    let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = named.iter().position(|n| *n == name) {
        return Some(at as u16);
    }
    if named.len() >= NAMES {
        return None;
    }
    named.push(name);
    Some((named.len() - 1) as u16)
}

/// Per kind of thread and name: nanoseconds in it less those in the spans
/// inside it, all its nanoseconds, how many ended, and (`=2`) processor
/// cycles in all of it. Never taken back: a frame is what they gained.
const FIELDS: usize = 4;
const SELF: usize = 0;
const INCL: usize = 1;
const COUNT: usize = 2;
const CPU: usize = 3;
const SLOTS: usize = CLASSES * NAMES;
static ACC: [AtomicU64; SLOTS * FIELDS] = [const { AtomicU64::new(0) }; SLOTS * FIELDS];

fn put(class: usize, id: u16, field: usize, n: u64) {
    if n != 0 {
        ACC[(class * NAMES + id as usize) * FIELDS + field].fetch_add(n, Relaxed);
    }
}

/// The most spans open at once on a thread that are timed.
const DEEPEST: usize = 48;
/// With `=2`: spans of the lane and the relay this deep or less are given
/// their processor time (0: the outermost).
const CPU_DEPTH: usize = 3;

/// A span open on this thread.
struct Opened {
    serial: u32,
    id: u16,
    /// When it began (or was last cut, [`Local::cut`]), ns.
    began: u64,
    /// The ns of the spans inside it that ended since.
    child: u64,
    /// The thread's processor cycles then (0: not read).
    cycles: u64,
    /// Of the wall timeline, the channel an outermost span counts in.
    channel: u8,
}

/// What a thread keeps of its spans.
struct Local {
    class: usize,
    /// Names as given (their place and length) and their numbers.
    known: Vec<(usize, usize, u16)>,
    stack: Vec<Opened>,
    serial: u32,
}

impl Local {
    fn new(class: usize) -> Local {
        Local { class, known: Vec::new(), stack: Vec::new(), serial: 0 }
    }

    fn id(&mut self, name: &'static str) -> Option<u16> {
        let key = (name.as_ptr() as usize, name.len());
        if let Some(&(.., id)) = self.known.iter().find(|k| (k.0, k.1) == key) {
            return Some(id);
        }
        let id = intern(name)?;
        self.known.push((key.0, key.1, id));
        Some(id)
    }

    /// Whether a span opened now is given its processor time (`mode`).
    fn wants_cycles(&self, mode: u8) -> bool {
        let thread = mode >= 3 || (mode == 2 && (self.class == LANE || self.class == RELAY));
        thread && self.stack.len() < CPU_DEPTH
    }

    /// Opens span `id` at `now`: its number (0: too deep, not timed). An
    /// outermost one counts in `channel` of the wall timeline.
    fn begin(&mut self, id: u16, now: u64, cycles: u64, channel: u8) -> u32 {
        if self.stack.len() >= DEEPEST {
            return 0;
        }
        let channel = if self.stack.is_empty() { channel } else { NO_CHANNEL };
        self.serial = self.serial.wrapping_add(1).max(1);
        self.stack.push(Opened { serial: self.serial, id, began: now, child: 0, cycles, channel });
        self.serial
    }

    /// Ends span `serial` at `now`: what it adds, by name and field, goes to
    /// `out`, and an outermost one's time to `busy` (channel, from, to).
    /// (Spans end in the opposite order of their beginning; one that does not
    /// is taken out of the middle, those above it keep theirs.)
    fn finish(
        &mut self,
        serial: u32,
        now: u64,
        cycles: impl FnOnce() -> u64,
        out: &mut impl FnMut(u16, usize, u64),
        busy: &mut impl FnMut(u8, u64, u64),
    ) {
        let Some(at) = self.stack.iter().rposition(|o| o.serial == serial) else {
            return;
        };
        let o = self.stack.remove(at);
        busy(o.channel, o.began, now);
        let took = now.saturating_sub(o.began);
        out(o.id, SELF, took.saturating_sub(o.child));
        out(o.id, INCL, took);
        out(o.id, COUNT, 1);
        if o.cycles != 0 {
            out(o.id, CPU, cycles().saturating_sub(o.cycles));
        }
        if let Some(parent) = at.checked_sub(1).and_then(|p| self.stack.get_mut(p)) {
            parent.child += took;
        }
    }

    /// The spans open at `now` give what they have so far (not counted as
    /// ended) and go on from there: a frame's record holds what was done in
    /// it, a span across two frames is split between them.
    fn cut(&mut self, now: u64, cycles: u64, out: &mut impl FnMut(u16, usize, u64), busy: &mut impl FnMut(u8, u64, u64)) {
        for at in (0..self.stack.len()).rev() {
            let o = &mut self.stack[at];
            busy(o.channel, o.began, now);
            let took = now.saturating_sub(o.began);
            out(o.id, SELF, took.saturating_sub(o.child));
            out(o.id, INCL, took);
            if o.cycles != 0 && cycles != 0 {
                out(o.id, CPU, cycles.saturating_sub(o.cycles));
                o.cycles = cycles;
            }
            o.began = now;
            o.child = 0;
            if at > 0 {
                self.stack[at - 1].child += took;
            }
        }
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Local>> = const { RefCell::new(None) };
}

fn with_local<R>(f: impl FnOnce(&mut Local) -> R) -> Option<R> {
    LOCAL
        .try_with(|local| {
            let mut local = local.try_borrow_mut().ok()?;
            let local = local.get_or_insert_with(|| {
                let class = class_of(std::thread::current().name());
                register(class);
                Local::new(class)
            });
            Some(f(local))
        })
        .ok()
        .flatten()
}

/// Nanoseconds since the first asked.
fn now_ns() -> u64 {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> *mut std::ffi::c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcess() -> *mut std::ffi::c_void;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> *mut std::ffi::c_void;
    fn QueryThreadCycleTime(thread: *mut std::ffi::c_void, cycles: *mut u64) -> i32;
    fn QueryProcessCycleTime(process: *mut std::ffi::c_void, cycles: *mut u64) -> i32;
    fn QueryIdleProcessorCycleTime(bytes: *mut u32, cycles: *mut u64) -> i32;
}

/// A thread that opened a span: its kind, a handle of ours, its processor
/// cycles when last read.
struct Thread {
    class: usize,
    handle: usize,
    last: u64,
}

static THREADS: Mutex<Vec<Thread>> = Mutex::new(Vec::new());

/// The calling thread is read at each present from now on ([`cycles_now`]).
fn register(class: usize) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        /// `THREAD_QUERY_LIMITED_INFORMATION`.
        const QUERY: u32 = 0x0800;
        // SAFETY: our own thread; the handle stays open for as long as the
        // process runs (a thread that ended is read as it ended).
        let handle = unsafe { OpenThread(QUERY, 0, GetCurrentThreadId()) };
        if handle.is_null() {
            return;
        }
        let last = thread_cycles();
        THREADS.lock().unwrap_or_else(|e| e.into_inner()).push(Thread { class, handle: handle as usize, last });
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    let _ = class;
}

/// What the threads that opened spans gained in processor cycles since the
/// last call, by kind; then the whole process's cycles and the processors'
/// idle cycles so far (sums of all, as they stand).
fn cycles_now() -> ([u64; CLASSES], u64, u64) {
    let mut by_class = [0u64; CLASSES];
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        for t in THREADS.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            let mut cycles = 0u64;
            // SAFETY: a handle kept open, and a place for the answer.
            if unsafe { QueryThreadCycleTime(t.handle as _, &mut cycles) } != 0 {
                by_class[t.class] += cycles.saturating_sub(t.last);
                t.last = cycles;
            }
        }
        let (mut process, mut idle) = (0u64, [0u64; 256]);
        let mut bytes = std::mem::size_of_val(&idle) as u32;
        // SAFETY: our own process's pseudo handle; a buffer of `bytes`.
        let idle = unsafe {
            QueryProcessCycleTime(GetCurrentProcess(), &mut process);
            if QueryIdleProcessorCycleTime(&mut bytes, idle.as_mut_ptr()) != 0 {
                idle[..(bytes as usize / 8).min(256)].iter().sum()
            } else {
                0
            }
        };
        (by_class, process, idle)
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        (by_class, 0, 0)
    }
}

/// This thread's processor cycles so far (at least 1), and the processor's
/// time stamp counter, which they count in.
fn cycles_and_clock() -> (u64, u64) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let mut cycles = 0u64;
        // SAFETY: this thread's pseudo handle and a place for the answer; the
        // time stamp counter is read by an instruction any x86-64 has.
        unsafe {
            QueryThreadCycleTime(GetCurrentThread(), &mut cycles);
            (cycles.max(1), std::arch::x86_64::_rdtsc())
        }
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        (1, 0)
    }
}

fn thread_cycles() -> u64 {
    cycles_and_clock().0
}

/// A span timed here: from [`open`] until dropped, or until [`Open::next`].
pub(crate) struct Open(u32);

impl Open {
    /// The span ends here and one named `name` begins.
    #[inline(always)]
    pub(crate) fn next(&mut self, name: &'static str) {
        if self.0 != 0 {
            finish(std::mem::take(&mut self.0));
        }
        if on() {
            self.0 = begin(name);
        }
    }
}

impl Drop for Open {
    #[inline(always)]
    fn drop(&mut self) {
        if self.0 != 0 {
            finish(self.0);
        }
    }
}

/// A span named `name`, timed if the stages are ([`on`]). (Through
/// [`crate::timeline::span`] for the spans the timeline has too; directly for
/// marks of this alone.)
#[inline(always)]
pub(crate) fn open(name: &'static str) -> Open {
    if on() { Open(begin(name)) } else { Open(0) }
}

#[inline(never)]
fn begin(name: &'static str) -> u32 {
    let now = now_ns();
    let mode = mode();
    with_local(|local| {
        let Some(id) = local.id(name) else {
            return 0;
        };
        let cycles = if local.wants_cycles(mode) { thread_cycles() } else { 0 };
        let channel = if local.stack.is_empty() { channel_of(local.class, name) } else { NO_CHANNEL };
        local.begin(id, now, cycles, channel)
    })
    .unwrap_or(0)
}

#[inline(never)]
fn finish(serial: u32) {
    let now = now_ns();
    with_local(|local| {
        let class = local.class;
        local.finish(serial, now, thread_cycles, &mut |id, field, n| put(class, id, field, n), &mut bin_busy);
    });
}

/// The wall timeline's channels: how many threads of a kind were in an
/// outermost span of theirs (ns in each bin of 1 ms, summed over threads),
/// then events (how many in the bin).
const CHANNELS: usize = 13;
const C_LANE_WORKED: u8 = 0;
const C_LANE_LISTS: u8 = 1;
const C_LANE_STOOD: u8 = 2;
const C_LISTS: u8 = 3;
const C_RELAY: u8 = 4;
const C_SEND: u8 = 5;
const C_HELPERS: u8 = 6;
const C_OURS: u8 = 7;
const C_TITLE: u8 = 8;
/// From here on, events.
const C_EVENTS: usize = 9;
const C_SUBMITS: u8 = 9;
const C_PRESENTS: u8 = 10;
const C_BEGUN: u8 = 11;
/// A frame-end fence value set, told to the title (`crate::frame_end`).
const C_FRAME_END: u8 = 12;
const NO_CHANNEL: u8 = u8::MAX;
const CHANNEL_NAMES: [&str; CHANNELS] = [
    "the lane in a job",
    "the lane stood at lists not yet translated",
    "the lane stood otherwise",
    "translators",
    "the relay",
    "the send stage",
    "landing and wide threads",
    "other threads of ours",
    "the title's threads in our code",
    "the title's submit calls",
    "the title's presents",
    "the title's frames begun",
    "frame-end fence values set",
];

/// The channel an outermost span named `name` on a thread of kind `class`
/// counts in (the title's waits for room and for its present: none).
fn channel_of(class: usize, name: &str) -> u8 {
    match class {
        LANE if name.starts_with("the line: stood at lists") => C_LANE_LISTS,
        LANE if name.starts_with("the line: stood") => C_LANE_STOOD,
        LANE => C_LANE_WORKED,
        LISTS => C_LISTS,
        RELAY => C_RELAY,
        SEND => C_SEND,
        LAND | WIDE => C_HELPERS,
        OURS => C_OURS,
        _ if name.starts_with("a present waits") || name.starts_with("a submission waits") => NO_CHANNEL,
        _ => C_TITLE,
    }
}

const MS: u64 = 1_000_000;
/// Bins kept: 4 s.
const RING: usize = 4096;
static BINS: [AtomicU32; RING * CHANNELS] = [const { AtomicU32::new(0) }; RING * CHANNELS];
/// The bins before this one (ms since the base) were taken by a frame's record.
static TAKEN_TO: AtomicU64 = AtomicU64::new(0);

/// `[from, to)` (ns) of a thread in `channel`, into the bins not taken yet.
fn bin_busy(channel: u8, from: u64, to: u64) {
    if channel == NO_CHANNEL || to <= from {
        return;
    }
    let last = (to - 1) / MS;
    let first = (from / MS).max(TAKEN_TO.load(Relaxed)).max(last.saturating_sub(RING as u64 - 1));
    for bin in first..=last {
        let ns = to.min((bin + 1) * MS) - from.max(bin * MS);
        BINS[(bin as usize % RING) * CHANNELS + channel as usize].fetch_add(ns as u32, Relaxed);
    }
}

/// An event of `channel` now.
fn bin_event(channel: u8) {
    let bin = now_ns() / MS;
    if bin >= TAKEN_TO.load(Relaxed) {
        BINS[(bin as usize % RING) * CHANNELS + channel as usize].fetch_add(1, Relaxed);
    }
}

/// The bins `[from, to)` taken (and emptied), `CHANNELS` values each.
fn take_bins(from: u64, to: u64) -> Vec<u32> {
    let from = from.max(to.saturating_sub(RING as u64));
    let mut out = Vec::with_capacity((to.saturating_sub(from) as usize) * CHANNELS);
    for bin in from..to {
        let at = (bin as usize % RING) * CHANNELS;
        out.extend(BINS[at..at + CHANNELS].iter().map(|b| b.swap(0, Relaxed)));
    }
    TAKEN_TO.store(to, Relaxed);
    out
}

/// `mutex` locked; with the stages on, a wait for it is a span named
/// `contended` (taken at once, nothing is timed).
pub(crate) fn lock<'a, T>(mutex: &'a Mutex<T>, contended: &'static str) -> MutexGuard<'a, T> {
    if on() {
        match mutex.try_lock() {
            Ok(held) => return held,
            Err(TryLockError::Poisoned(e)) => return e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                let _waiting = open(contended);
                return mutex.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
    }
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the frames held, counted where it happens ([`add`]).
const COUNTERS: usize = 8;
/// Submissions the lane prepared (turns), the title's parts in them, their lists.
pub(crate) const TURNS: usize = 0;
pub(crate) const PARTS: usize = 1;
pub(crate) const LISTS_SENT: usize = 2;
/// Bytes of title memory copied into its host copies (the frame line's copies).
pub(crate) const COPIED: usize = 3;
/// List calls the translators translated, and lists.
pub(crate) const CALLS: usize = 4;
pub(crate) const TRANSLATED: usize = 5;
/// The title's submit calls and presents.
const TITLE_SUBMITS: usize = 6;
const TITLE_PRESENTS: usize = 7;
static COUNTS: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

/// `n` more of `what` (one of the counters above), with the stages on.
#[inline(always)]
pub(crate) fn add(what: usize, n: u64) {
    if on() {
        COUNTS[what].fetch_add(n, Relaxed);
    }
}

/// The first submit call of the title since the lane's last present (ns + 1;
/// 0: none yet).
static FIRST_SUBMIT: AtomicU64 = AtomicU64::new(0);
/// When the title's presents came that the lane has not presented yet.
static PRESENTED: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());

/// The title submitted lists (on its thread).
#[inline(always)]
pub(crate) fn title_submitted() {
    if on() {
        COUNTS[TITLE_SUBMITS].fetch_add(1, Relaxed);
        let _ = FIRST_SUBMIT.compare_exchange(0, now_ns() + 1, Relaxed, Relaxed);
        bin_event(C_SUBMITS);
    }
}

/// The title presented (its present goes into the lane's line).
#[inline(always)]
pub(crate) fn title_presented() {
    if on() {
        COUNTS[TITLE_PRESENTS].fetch_add(1, Relaxed);
        let mut presented = PRESENTED.lock().unwrap_or_else(|e| e.into_inner());
        if presented.len() >= 8 {
            presented.pop_front();
        }
        presented.push_back(now_ns());
        drop(presented);
        bin_event(C_PRESENTS);
    }
}

/// The title began a frame (for the wall timeline; the count is
/// [`crate::frame::current`]'s).
#[inline(always)]
pub(crate) fn title_frame_begun() {
    if on() {
        bin_event(C_BEGUN);
    }
}

/// Since the lane's last present: frame-end signals the lane saw, and those
/// of them set before their landing point (`crate::frame_end`).
static FRAME_ENDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The lane saw a frame-end signal (`crate::frame_end`).
#[inline(always)]
pub(crate) fn frame_end_seen() {
    if on() {
        FRAME_ENDS[0].fetch_add(1, Relaxed);
    }
}

/// A frame-end fence value was set (told to the title), whichever thread
/// set it; `early`: before its landing point.
#[inline(always)]
pub(crate) fn frame_end_set(early: bool) {
    if on() {
        if early {
            FRAME_ENDS[1].fetch_add(1, Relaxed);
        }
        bin_event(C_FRAME_END);
    }
}

/// What a frame's record holds besides the spans: [`COUNTS`] and the other
/// counters that only grow (as they moved in the frame), then values taken
/// at the present. `(name, unit)`; the unit turns the raw number into what
/// the lines say.
const CONTENT: [(&str, Unit); 40] = [
    ("turns of the lane", Unit::Count),
    ("the title's parts in them", Unit::Count),
    ("lists in them", Unit::Count),
    ("title memory copied MB", Unit::Mb),
    ("list calls translated", Unit::Count),
    ("lists translated", Unit::Count),
    ("the title's submit calls", Unit::Count),
    ("the title's presents", Unit::Count),
    ("draws", Unit::Count),
    ("dispatches", Unit::Count),
    ("write-watch askings on the lane", Unit::Count),
    ("their ms (write watch, lane)", Unit::Ns),
    ("kernel askings on the lane", Unit::Count),
    ("their ms (kernel, lane)", Unit::Ns),
    ("kernel askings on all threads", Unit::Count),
    ("their ms (kernel, all)", Unit::Ns),
    ("BLAS built", Unit::Count),
    ("BLAS refitted", Unit::Count),
    ("TLAS built", Unit::Count),
    ("structure operations", Unit::Count),
    ("BLAS preparation ms", Unit::Us),
    ("TLAS preparation ms", Unit::Us),
    ("the title's frames begun", Unit::Count),
    // Read at the present, with VICTORY_SUBMIT_STAGES=3 (whole threads, in
    // spans or not, from the first span they opened on).
    ("on a processor: the lane ms", Unit::Cycles),
    ("on a processor: the relay ms", Unit::Cycles),
    ("on a processor: the send stage ms", Unit::Cycles),
    ("on a processor: the landing threads ms", Unit::Cycles),
    ("on a processor: the wide threads ms", Unit::Cycles),
    ("on a processor: the translators ms", Unit::Cycles),
    ("on a processor: other threads of ours ms", Unit::Cycles),
    ("on a processor: the title's threads that came into our code ms", Unit::Cycles),
    ("on a processor: the whole process ms", Unit::Cycles),
    ("the processors idle ms (all of them)", Unit::Cycles),
    // Values at the present (not grown).
    ("submissions in the line at the present", Unit::Count),
    ("the present in the line ms", Unit::Ns),
    ("the title's first submit, ms into the frame", Unit::Ns),
    ("the lane on a processor ms", Unit::Cycles),
    ("the lane's present-to-present ms", Unit::Ns),
    // Since the present before (`crate::frame_end`; added at the end, round 24).
    ("frame-end signals on the lane", Unit::Count),
    ("frame-end values set early", Unit::Count),
];
/// Of [`CONTENT`], those that only grow.
const GROWN: usize = 33;
/// Of [`CONTENT`], the whole threads' processor time by kind (then the
/// process's, then the idle processors').
const CPU_AT: usize = 23;
const QUEUED_AT: usize = 33;
const LAG: usize = 34;
const FIRST: usize = 35;
const LANE_CPU: usize = 36;
const INTERVAL: usize = 37;
const FRAME_END_SIGNALS: usize = 38;
const FRAME_END_EARLY: usize = 39;
/// The whole threads' processor cycles by kind, summed over presents.
static CLASS_CYCLES: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
const _: () = assert!(CPU_AT + CLASSES + 2 == GROWN && FRAME_END_EARLY + 1 == CONTENT.len());
/// A value not known in a frame.
const UNKNOWN: u64 = u64::MAX;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Unit {
    Count,
    Mb,
    Ns,
    Us,
    Cycles,
}

impl Unit {
    /// `raw` in the line's unit; `tsc` the time stamp counter's rate (Hz).
    fn of(self, raw: u64, tsc: f64) -> f64 {
        let raw = raw as f64;
        match self {
            Unit::Count => raw,
            Unit::Mb => raw / (1u64 << 20) as f64,
            Unit::Ns => raw / 1e6,
            Unit::Us => raw / 1e3,
            Unit::Cycles => {
                if tsc > 0.0 {
                    raw / tsc * 1e3
                } else {
                    0.0
                }
            }
        }
    }
}

/// The counters of [`CONTENT`] that only grow, as they stand.
fn grown_now() -> [u64; GROWN] {
    let mut now = [0u64; GROWN];
    for (n, c) in now.iter_mut().zip(&COUNTS) {
        *n = c.load(Relaxed);
    }
    #[cfg(windows)]
    {
        now[8] = crate::draw::drawn();
        now[9] = crate::draw::dispatched();
        now[10..16].copy_from_slice(&crate::watch::ask_counts());
        now[16..22].copy_from_slice(&crate::hwrt::stage_counts());
    }
    now[22] = crate::frame::current();
    if mode() >= 3 {
        let (by_class, process, idle) = cycles_now();
        for (c, cycles) in by_class.iter().enumerate() {
            now[CPU_AT + c] = CLASS_CYCLES[c].fetch_add(*cycles, Relaxed) + cycles;
        }
        now[CPU_AT + CLASSES] = process;
        now[CPU_AT + CLASSES + 1] = idle;
    }
    now
}

/// One frame of the lane: present to present.
struct Frame {
    /// The spans that moved in it: kind of thread and name, and what they
    /// gained ([`FIELDS`]).
    spans: Vec<(u16, [u64; FIELDS])>,
    content: [u64; CONTENT.len()],
    /// The wall timeline: per 1 ms from the frame's start, [`CHANNELS`]
    /// values each (busy channels: ns summed over threads; events: how many).
    bins: Vec<u32>,
}

impl Frame {
    fn ms(&self) -> f64 {
        Unit::Ns.of(self.content[INTERVAL], 0.0)
    }
}

/// What [`frame`] keeps between presents.
struct Frames {
    at: u64,
    acc: Vec<u64>,
    grown: [u64; GROWN],
    lane_cycles: u64,
    /// The first bin (ms) of the frame going on.
    bin: u64,
    /// Since when the frames in `window` were kept, and the time stamp
    /// counter then.
    from: u64,
    clock: u64,
    window: Vec<Frame>,
}

static FRAMES: Mutex<Option<Frames>> = Mutex::new(None);

/// A frame was presented: on the lane, at the host's present. What moved
/// since the last is that frame's; every 5 s the frames go to the lines.
pub(crate) fn frame() {
    if !on() {
        return;
    }
    let _own = open("lane stages: the frame's record (VICTORY_SUBMIT_STAGES)");
    let now = now_ns();
    let (cycles, clock) = cycles_and_clock();
    with_local(|local| {
        let class = local.class;
        local.cut(now, cycles, &mut |id, field, n| put(class, id, field, n), &mut bin_busy);
    });
    let grown = grown_now();
    let first = FIRST_SUBMIT.swap(0, Relaxed);
    let presented = PRESENTED.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
    #[cfg(windows)]
    let queued = crate::queue::queued();
    #[cfg(not(windows))]
    let queued = UNKNOWN;
    let mut held = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(f) = held.as_mut() else {
        *held = Some(Frames {
            at: now,
            acc: ACC.iter().map(|a| a.load(Relaxed)).collect(),
            grown,
            lane_cycles: cycles,
            bin: now / MS,
            from: now,
            clock,
            window: Vec::new(),
        });
        take_bins(0, now / MS);
        return;
    };
    let bins = take_bins(f.bin, now / MS);
    f.bin = now / MS;
    let mut spans = Vec::with_capacity(256);
    for slot in 0..SLOTS {
        let mut gained = [0u64; FIELDS];
        for (field, g) in gained.iter_mut().enumerate() {
            let at = slot * FIELDS + field;
            let v = ACC[at].load(Relaxed);
            *g = v.wrapping_sub(f.acc[at]);
            f.acc[at] = v;
        }
        if gained.iter().any(|&g| g != 0) {
            spans.push((slot as u16, gained));
        }
    }
    let mut content = [UNKNOWN; CONTENT.len()];
    for i in 0..GROWN {
        content[i] = grown[i].wrapping_sub(f.grown[i]);
    }
    content[QUEUED_AT] = queued;
    content[LAG] = presented.map_or(UNKNOWN, |at| now.saturating_sub(at));
    content[FIRST] = if first == 0 { UNKNOWN } else { (first - 1).saturating_sub(f.at) };
    if mode() < 3 {
        content[CPU_AT..GROWN].fill(UNKNOWN);
    }
    content[LANE_CPU] = if mode() >= 2 { cycles.saturating_sub(f.lane_cycles) } else { UNKNOWN };
    content[INTERVAL] = now.saturating_sub(f.at);
    content[FRAME_END_SIGNALS] = FRAME_ENDS[0].swap(0, Relaxed);
    content[FRAME_END_EARLY] = FRAME_ENDS[1].swap(0, Relaxed);
    (f.at, f.grown, f.lane_cycles) = (now, grown, cycles);
    f.window.push(Frame { spans, content, bins });
    if now.saturating_sub(f.from) >= 5_000_000_000 {
        let secs = (now - f.from) as f64 / 1e9;
        let tsc = clock.saturating_sub(f.clock) as f64 / secs;
        let frames = std::mem::take(&mut f.window);
        (f.from, f.clock) = (now, clock);
        drop(held);
        let names = NAMED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        send(Window { frames, names, tsc, secs, mode: mode() });
    }
}

/// The frames of 5 s, for the lines.
struct Window {
    frames: Vec<Frame>,
    names: Vec<&'static str>,
    /// The time stamp counter's rate (Hz), which processor cycles count in.
    tsc: f64,
    secs: f64,
    mode: u8,
}

/// The lines are written by a thread of their own, not by the lane.
fn send(window: Window) {
    static TO: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Window>>>> = OnceLock::new();
    let to = TO.get_or_init(|| {
        let (to, from) = std::sync::mpsc::channel::<Window>();
        std::thread::Builder::new()
            .name("victory-stages".into())
            .spawn(move || {
                let mut file = Dump::new();
                for window in from {
                    for line in lines(&window, long_ms()) {
                        tracing::info!("{line}");
                    }
                    file.write(&window);
                }
            })
            .ok()
            .map(|_| Mutex::new(to))
    });
    if let Some(to) = to {
        let _ = to.lock().unwrap_or_else(|e| e.into_inner()).send(window);
    }
}

/// The median of `v` (sorted here); 0 if empty.
fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

/// Of one name, over the long or the short frames: the self ms a frame
/// (median, mean), ends a frame, incl ms (mean), processor ms (mean; `None`
/// if not read).
#[derive(Clone, Copy, Default, Debug)]
struct Seen {
    median: f64,
    mean: f64,
    count: f64,
    incl: f64,
    cpu: Option<f64>,
}

fn seen(frames: &[usize], values: &[[u64; FIELDS]], tsc: f64) -> Seen {
    let mut own: Vec<f64> = frames.iter().map(|&i| Unit::Ns.of(values[i][SELF], 0.0)).collect();
    let pick = |field: usize, unit: Unit| -> Vec<f64> { frames.iter().map(|&i| unit.of(values[i][field], tsc)).collect() };
    let cpu = frames.iter().any(|&i| values[i][CPU] != 0).then(|| mean(&pick(CPU, Unit::Cycles)));
    Seen {
        mean: mean(&own),
        median: median(&mut own),
        count: mean(&pick(COUNT, Unit::Count)),
        incl: mean(&pick(INCL, Unit::Ns)),
        cpu,
    }
}

/// The lines of a window: what the frames held, then each kind of thread's
/// stages, long | short.
fn lines(w: &Window, long: f64) -> Vec<String> {
    let n = w.frames.len();
    if n < 4 {
        return Vec::new();
    }
    let longs: Vec<usize> = (0..n).filter(|&i| w.frames[i].ms() >= long).collect();
    let shorts: Vec<usize> = (0..n).filter(|&i| w.frames[i].ms() < long).collect();
    let pairs = (1..n).filter(|&i| w.frames[i - 1].ms() >= long && w.frames[i].ms() < long).count();
    // Per slot: what it gained in each frame.
    let mut by_slot: std::collections::BTreeMap<u16, Vec<[u64; FIELDS]>> = std::collections::BTreeMap::new();
    for (i, frame) in w.frames.iter().enumerate() {
        for &(slot, gained) in &frame.spans {
            by_slot.entry(slot).or_insert_with(|| vec![[0; FIELDS]; n])[i] = gained;
        }
    }
    let name_of = |slot: u16| w.names.get(slot as usize % NAMES).copied().unwrap_or("?");
    // Per kind of thread and frame: ms in spans (the lane's apart: working,
    // and standing in the line).
    let mut worked = vec![[0.0f64; CLASSES]; n];
    let mut stood = vec![0.0f64; n];
    for (&slot, values) in &by_slot {
        let class = slot as usize / NAMES;
        let standing = class == LANE && name_of(slot).starts_with("the line: stood");
        for (i, v) in values.iter().enumerate() {
            let ms = Unit::Ns.of(v[SELF], 0.0);
            if standing {
                stood[i] += ms;
            } else {
                worked[i][class] += ms;
            }
        }
    }
    let both = |values: &dyn Fn(usize) -> f64| -> String {
        let mut l: Vec<f64> = longs.iter().map(|&i| values(i)).collect();
        let mut s: Vec<f64> = shorts.iter().map(|&i| values(i)).collect();
        format!("{:.2} | {:.2}", median(&mut l), median(&mut s))
    };
    let mut out = Vec::new();
    let mut ms_long: Vec<f64> = longs.iter().map(|&i| w.frames[i].ms()).collect();
    let mut ms_short: Vec<f64> = shorts.iter().map(|&i| w.frames[i].ms()).collect();
    let threads: Vec<String> = (1..CLASSES).map(|c| format!("{} {}", CLASS_NAMES[c], both(&|i| worked[i][c]))).collect();
    out.push(format!(
        "lane stages (VICTORY_SUBMIT_STAGES={}), {:.1} s: {} long frames (>= {long} ms, median {:.1} ms), {} short (median {:.1} ms); a long \
         frame followed by a short one {pairs} times of {}; per frame, medians long | short: the lane worked (in spans, standing in the \
         line left out) {} ms, stood in the line {} ms, on a processor {} ms; ms in spans on {}",
        w.mode,
        w.secs,
        longs.len(),
        median(&mut ms_long),
        shorts.len(),
        median(&mut ms_short),
        n - 1,
        both(&|i| worked[i][LANE]),
        both(&|i| stood[i]),
        if w.mode >= 2 { both(&|i| Unit::Cycles.of(w.frames[i].content[LANE_CPU], w.tsc)) } else { "-".into() },
        threads.join(", "),
    ));
    // What the frames held.
    let content: Vec<String> = CONTENT
        .iter()
        .enumerate()
        .filter(|&(k, _)| k != LANE_CPU && k != INTERVAL && w.frames.iter().any(|f| f.content[k] != UNKNOWN))
        .map(|(k, &(name, unit))| {
            let pick = |of: &[usize]| -> (f64, f64) {
                let mut v: Vec<f64> =
                    of.iter().map(|&i| w.frames[i].content[k]).filter(|&raw| raw != UNKNOWN).map(|raw| unit.of(raw, w.tsc)).collect();
                let m = mean(&v);
                (median(&mut v), m)
            };
            let ((lm, la), (sm, sa)) = (pick(&longs), pick(&shorts));
            format!("{name} {lm:.2} | {sm:.2} ({la:.2} | {sa:.2})")
        })
        .collect();
    out.push(format!("lane stages: what the frames held, medians long | short (means): {}", content.join(", ")));
    // The wall timeline.
    for (of, what, reach, before) in [
        (&longs, "the long frames from their start", 60, false),
        (&longs, "the long frames before their present", 60, true),
        (&shorts, "the short frames from their start", 20, false),
    ] {
        if let Some(text) = timeline(w, of, reach, before) {
            out.push(format!(
                "lane stages, wall timeline of {what} (mean per {BUCKET} ms, earliest first; busy: threads in a span at once; events: \
                 how many): {text}"
            ));
        }
    }
    // Each kind of thread's stages, the largest first.
    for class in 0..CLASSES {
        let mut entries: Vec<(f64, String)> = Vec::new();
        for (&slot, values) in &by_slot {
            if slot as usize / NAMES != class {
                continue;
            }
            let (l, s) = (seen(&longs, values, w.tsc), seen(&shorts, values, w.tsc));
            let weight = l.mean + s.mean;
            let least = if class == LANE { 0.005 } else { 0.05 };
            if l.mean.max(s.mean) < least {
                continue;
            }
            let mut text = format!(
                "{}: {:.2}/{:.2} x{:.1} | {:.2}/{:.2} x{:.1}",
                name_of(slot),
                l.median,
                l.mean,
                l.count,
                s.median,
                s.mean,
                s.count
            );
            if (l.incl - l.mean).abs() >= 0.05 || (s.incl - s.mean).abs() >= 0.05 {
                text += &format!(" incl {:.2} | {:.2}", l.incl, s.incl);
            }
            if l.cpu.is_some() || s.cpu.is_some() {
                text += &format!(" cpu {:.2} | {:.2}", l.cpu.unwrap_or(0.0), s.cpu.unwrap_or(0.0));
            }
            entries.push((weight, text));
        }
        if entries.is_empty() {
            continue;
        }
        entries.sort_by(|a, b| b.0.total_cmp(&a.0));
        if class != LANE {
            entries.truncate(16);
        }
        let chunks: Vec<&[(f64, String)]> = entries.chunks(12).collect();
        for (at, chunk) in chunks.iter().enumerate() {
            out.push(format!(
                "lane stages, {} [{}/{}], ms a frame long | short (median/mean of the time in a stage less the stages inside it, x \
                 how often it ended; incl: with those inside, mean; cpu: on a processor, mean, of incl): {}",
                CLASS_NAMES[class],
                at + 1,
                chunks.len(),
                chunk.iter().map(|e| e.1.as_str()).collect::<Vec<_>>().join("; ")
            ));
        }
    }
    out
}

/// The wall timeline's buckets, ms.
const BUCKET: usize = 5;

/// Of the frames `of`, each channel's mean per [`BUCKET`]: the first
/// `reach` ms of them, or (`before`) the last `reach` ms before their
/// present. A bucket only some frames reach is the mean of those.
fn timeline(w: &Window, of: &[usize], reach: usize, before: bool) -> Option<String> {
    let buckets = reach / BUCKET;
    // Per channel and bucket: the sum over frames, and the frames' ms in it.
    let mut sums = vec![[0.0f64; CHANNELS]; buckets];
    let mut covered = vec![0.0f64; buckets];
    let mut frames = vec![0usize; buckets];
    for &i in of {
        let bins = &w.frames[i].bins;
        let n = bins.len() / CHANNELS;
        for (b, (sum, (cov, seen))) in sums.iter_mut().zip(covered.iter_mut().zip(frames.iter_mut())).enumerate() {
            let range = if before {
                let end = n.saturating_sub((buckets - 1 - b) * BUCKET);
                end.saturating_sub(BUCKET)..end
            } else {
                (b * BUCKET).min(n)..((b + 1) * BUCKET).min(n)
            };
            if range.is_empty() {
                continue;
            }
            *cov += range.len() as f64;
            *seen += 1;
            for ms in range {
                for (c, s) in sum.iter_mut().enumerate() {
                    *s += bins[ms * CHANNELS + c] as f64;
                }
            }
        }
    }
    if frames.iter().all(|&f| f == 0) {
        return None;
    }
    let channels: Vec<String> = (0..CHANNELS)
        .map(|c| {
            let values: Vec<String> = (0..buckets)
                .map(|b| {
                    if frames[b] == 0 {
                        "-".into()
                    } else if c < C_EVENTS {
                        format!("{:.1}", sums[b][c] / (covered[b] * MS as f64))
                    } else {
                        format!("{:.2}", sums[b][c] / frames[b] as f64)
                    }
                })
                .collect();
            format!("{} {}", CHANNEL_NAMES[c], values.join(" "))
        })
        .collect();
    Some(channels.join("; "))
}

/// `VICTORY_SUBMIT_STAGES_FILE=<path>`: every frame, tab separated.
struct Dump {
    file: Option<std::io::BufWriter<std::fs::File>>,
    frames: u64,
}

impl Dump {
    fn new() -> Dump {
        let file = std::env::var_os("VICTORY_SUBMIT_STAGES_FILE").and_then(|path| {
            match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => Some(std::io::BufWriter::new(file)),
                Err(e) => {
                    tracing::warn!(error = %e, path = ?path, "VICTORY_SUBMIT_STAGES_FILE: the file could not be opened");
                    None
                }
            }
        });
        let mut dump = Dump { file, frames: 0 };
        let head = format!(
            "# lane stages (VICTORY_SUBMIT_STAGES): F frame ms long {}\n# S frame class name self_us incl_us count cpu_us (classes: {})\n# B \
             frame channel values (per 1 ms from the frame's start, comma separated; busy channels: us summed over threads, events: \
             how many; channels: {})\n",
            CONTENT.iter().map(|c| c.0.replace(' ', "_")).collect::<Vec<_>>().join(" "),
            CLASS_NAMES.iter().enumerate().map(|(i, c)| format!("{i} {c}")).collect::<Vec<_>>().join(", "),
            CHANNEL_NAMES.iter().enumerate().map(|(i, c)| format!("{i} {c}")).collect::<Vec<_>>().join(", ")
        );
        dump.put(&head);
        dump
    }

    fn put(&mut self, text: &str) {
        use std::io::Write;
        if let Some(file) = self.file.as_mut()
            && file.write_all(text.as_bytes()).is_err()
        {
            self.file = None;
        }
    }

    fn write(&mut self, w: &Window) {
        if self.file.is_none() {
            return;
        }
        let long = long_ms();
        let mut text = String::new();
        for frame in &w.frames {
            use std::fmt::Write;
            self.frames += 1;
            let seq = self.frames;
            let _ = write!(text, "F\t{seq}\t{:.3}\t{}", frame.ms(), u8::from(frame.ms() >= long));
            for (k, &(_, unit)) in CONTENT.iter().enumerate() {
                let raw = frame.content[k];
                if raw == UNKNOWN {
                    text.push_str("\t-");
                } else {
                    let _ = write!(text, "\t{:.3}", unit.of(raw, w.tsc));
                }
            }
            text.push('\n');
            for &(slot, g) in &frame.spans {
                let name = w.names.get(slot as usize % NAMES).copied().unwrap_or("?");
                let _ = writeln!(
                    text,
                    "S\t{seq}\t{}\t{name}\t{}\t{}\t{}\t{:.0}",
                    slot as usize / NAMES,
                    g[SELF] / 1000,
                    g[INCL] / 1000,
                    g[COUNT],
                    Unit::Cycles.of(g[CPU], w.tsc) * 1e3
                );
            }
            let n = frame.bins.len() / CHANNELS;
            for c in 0..CHANNELS {
                if (0..n).all(|ms| frame.bins[ms * CHANNELS + c] == 0) {
                    continue;
                }
                let _ = write!(text, "B\t{seq}\t{c}\t");
                for ms in 0..n {
                    let v = frame.bins[ms * CHANNELS + c];
                    let v = if c < C_EVENTS { v / 1000 } else { v };
                    let _ = write!(text, "{}{v}", if ms == 0 { "" } else { "," });
                }
                text.push('\n');
            }
        }
        self.put(&text);
        if let Some(file) = self.file.as_mut() {
            use std::io::Write;
            let _ = file.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_1_2_or_3() {
        assert_eq!(mode_of(None), 0);
        assert_eq!(mode_of(Some("0")), 0);
        assert_eq!(mode_of(Some(" 1 ")), 1);
        assert_eq!(mode_of(Some("2")), 2);
        assert_eq!(mode_of(Some("3")), 3);
        assert_eq!(mode_of(Some("yes")), 0);
    }

    /// Spans the timeline does not want to hear of.
    fn idle(_: u8, _: u64, _: u64) {}

    #[test]
    fn threads_are_known_by_their_names() {
        assert_eq!(class_of(Some("victory-submit")), LANE);
        assert_eq!(class_of(Some("victory-relay")), RELAY);
        assert_eq!(class_of(Some("victory-send")), SEND);
        assert_eq!(class_of(Some("victory-land-3")), LAND);
        assert_eq!(class_of(Some("victory-wide-0")), WIDE);
        assert_eq!(class_of(Some("victory-list-11")), LISTS);
        assert_eq!(class_of(Some("victory-under-2")), OURS);
        assert_eq!(class_of(None), TITLE);
        assert_eq!(class_of(Some("main")), TITLE);
    }

    /// Collects what spans add, by name and field.
    fn sink(into: &mut Vec<(u16, usize, u64)>) -> impl FnMut(u16, usize, u64) + '_ {
        |id, field, n| into.push((id, field, n))
    }

    fn sum(got: &[(u16, usize, u64)], id: u16, field: usize) -> u64 {
        got.iter().filter(|g| g.0 == id && g.1 == field).map(|g| g.2).sum()
    }

    /// A span's own time leaves out the spans inside it; all of it is incl.
    #[test]
    fn a_span_less_those_inside_it() {
        let mut local = Local::new(LANE);
        let mut got = Vec::new();
        let outer = local.begin(0, 100, 0, C_OURS);
        let inner = local.begin(1, 110, 0, C_OURS);
        local.finish(inner, 140, || 0, &mut sink(&mut got), &mut idle);
        let second = local.begin(1, 150, 0, C_OURS);
        local.finish(second, 155, || 0, &mut sink(&mut got), &mut idle);
        local.finish(outer, 200, || 0, &mut sink(&mut got), &mut idle);
        assert_eq!(sum(&got, 1, SELF), 35);
        assert_eq!(sum(&got, 1, COUNT), 2);
        assert_eq!(sum(&got, 0, SELF), 65);
        assert_eq!(sum(&got, 0, INCL), 100);
        assert!(local.stack.is_empty());
    }

    /// At a present the open spans give what they have and go on: the two
    /// frames' parts add up to the whole, counted once, when it ends.
    #[test]
    fn spans_open_at_a_present_are_split_between_the_frames() {
        let mut local = Local::new(LANE);
        let mut first = Vec::new();
        let outer = local.begin(0, 0, 10, C_OURS);
        let inner = local.begin(1, 20, 30, C_OURS);
        local.cut(50, 70, &mut sink(&mut first), &mut idle);
        assert_eq!((sum(&first, 1, SELF), sum(&first, 0, SELF), sum(&first, 0, INCL)), (30, 20, 50));
        assert_eq!((sum(&first, 1, CPU), sum(&first, 0, CPU)), (40, 60));
        assert_eq!(sum(&first, 0, COUNT), 0);
        let mut second = Vec::new();
        local.finish(inner, 60, || 75, &mut sink(&mut second), &mut idle);
        local.finish(outer, 100, || 90, &mut sink(&mut second), &mut idle);
        assert_eq!((sum(&second, 1, SELF), sum(&second, 0, SELF), sum(&second, 0, INCL)), (10, 40, 50));
        assert_eq!((sum(&second, 1, CPU), sum(&second, 0, CPU)), (5, 20));
        assert_eq!((sum(&second, 0, COUNT), sum(&second, 1, COUNT)), (1, 1));
    }

    /// A span ended out of order is taken out of the middle; the rest go on.
    #[test]
    fn a_span_ended_out_of_order() {
        let mut local = Local::new(OURS);
        let mut got = Vec::new();
        let a = local.begin(0, 0, 0, C_OURS);
        let b = local.begin(1, 10, 0, C_OURS);
        local.finish(a, 20, || 0, &mut sink(&mut got), &mut idle);
        local.finish(b, 30, || 0, &mut sink(&mut got), &mut idle);
        local.finish(b, 40, || 0, &mut sink(&mut got), &mut idle);
        assert_eq!((sum(&got, 0, INCL), sum(&got, 1, INCL)), (20, 20));
        assert!(local.stack.is_empty());
    }

    /// Too deep: not timed, and its end does nothing.
    #[test]
    fn spans_too_deep_are_not_timed() {
        let mut local = Local::new(OURS);
        for i in 0..DEEPEST {
            assert_ne!(local.begin(0, i as u64, 0, C_OURS), 0);
        }
        assert_eq!(local.begin(0, 99, 0, C_OURS), 0);
        let mut got = Vec::new();
        local.finish(0, 100, || 0, &mut sink(&mut got), &mut idle);
        assert!(got.is_empty());
    }

    #[test]
    fn processor_time_only_for_the_lane_and_the_relay_with_2() {
        let mut lane = Local::new(LANE);
        assert!(lane.wants_cycles(2) && !lane.wants_cycles(1));
        for i in 0..CPU_DEPTH {
            lane.begin(0, i as u64, 1, C_OURS);
        }
        assert!(!lane.wants_cycles(2));
        assert!(Local::new(RELAY).wants_cycles(2));
        assert!(!Local::new(LAND).wants_cycles(2));
    }

    #[test]
    fn medians() {
        assert_eq!(median(&mut []), 0.0);
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), 2.5);
    }

    /// The lines take long and short frames apart, and count the pairs.
    #[test]
    fn the_lines_take_long_and_short_frames_apart() {
        let interval = |ms: u64| {
            let mut content = [0u64; CONTENT.len()];
            content[INTERVAL] = ms * 1_000_000;
            content[LANE_CPU] = UNKNOWN;
            content[TURNS] = ms / 10;
            content
        };
        // Slot 0 of the lane: 8 ms in long frames, 2 in short ones.
        let frames: Vec<Frame> = (0..8)
            .map(|i| {
                let long = i % 2 == 0;
                Frame {
                    spans: vec![(0, [if long { 8_000_000 } else { 2_000_000 }, 0, 1, 0])],
                    content: interval(if long { 55 } else { 18 }),
                    bins: Vec::new(),
                }
            })
            .collect();
        let w = Window { frames, names: vec!["submit: the stage"], tsc: 0.0, secs: 5.0, mode: 1 };
        let lines = lines(&w, 36.0);
        assert!(lines[0].contains("4 long frames (>= 36 ms, median 55.0 ms), 4 short (median 18.0 ms)"), "{}", lines[0]);
        assert!(lines[0].contains("a long frame followed by a short one 4 times of 7"), "{}", lines[0]);
        assert!(lines[0].contains("the lane worked (in spans, standing in the line left out) 8.00 | 2.00 ms"), "{}", lines[0]);
        assert!(lines[1].contains("turns of the lane 5.00 | 1.00"), "{}", lines[1]);
        assert!(lines[2].contains("submit: the stage: 8.00/8.00 x1.0 | 2.00/2.00 x1.0"), "{}", lines[2]);
    }

    /// Only an outermost span counts in the timeline, in the channel it
    /// began with; a cut gives the time so far and goes on from there.
    #[test]
    fn the_timeline_hears_of_outermost_spans() {
        let mut local = Local::new(LANE);
        let mut busy = Vec::new();
        let outer = local.begin(0, 0, 0, C_LANE_LISTS);
        let inner = local.begin(1, 10, 0, C_LANE_WORKED);
        local.cut(50, 0, &mut |_, _, _| {}, &mut |c, from, to| busy.push((c, from, to)));
        local.finish(inner, 60, || 0, &mut |_, _, _| {}, &mut |c, from, to| busy.push((c, from, to)));
        local.finish(outer, 80, || 0, &mut |_, _, _| {}, &mut |c, from, to| busy.push((c, from, to)));
        let heard: Vec<_> = busy.into_iter().filter(|b| b.0 != NO_CHANNEL).collect();
        assert_eq!(heard, vec![(C_LANE_LISTS, 0, 50), (C_LANE_LISTS, 50, 80)]);
    }

    #[test]
    fn channels_by_kind_and_name() {
        assert_eq!(channel_of(LANE, "the line: stood at lists not yet translated"), C_LANE_LISTS);
        assert_eq!(channel_of(LANE, "the line: stood with nothing in it"), C_LANE_STOOD);
        assert_eq!(channel_of(LANE, "the line: looking at it, between jobs"), C_LANE_WORKED);
        assert_eq!(channel_of(LISTS, "translating list calls"), C_LISTS);
        assert_eq!(channel_of(LAND, "x"), C_HELPERS);
        assert_eq!(channel_of(WIDE, "x"), C_HELPERS);
        assert_eq!(channel_of(OURS, "x"), C_OURS);
        assert_eq!(channel_of(TITLE, "a fault looked at"), C_TITLE);
        assert_eq!(channel_of(TITLE, "a present waits for the one before it to be sent"), NO_CHANNEL);
        assert_eq!(channel_of(TITLE, "a submission waits for room in the line"), NO_CHANNEL);
    }

    /// Time is spread over the 1 ms bins; bins already taken are not given
    /// more. (The only test of the bins, which are the process's.)
    #[test]
    fn busy_time_in_bins() {
        let t0 = TAKEN_TO.load(Relaxed) + 10;
        let base = t0 * MS;
        bin_busy(C_LISTS, base + 500_000, base + 2_250_000);
        bin_busy(NO_CHANNEL, base, base + 3 * MS);
        let got = take_bins(t0, t0 + 3);
        assert_eq!(got.len(), 3 * CHANNELS);
        let lists: Vec<u32> = (0..3).map(|ms| got[ms * CHANNELS + C_LISTS as usize]).collect();
        assert_eq!(lists, vec![500_000, 1_000_000, 250_000]);
        assert_eq!(got.iter().sum::<u32>(), 1_750_000);
        // Begun before the bins taken: only what is after them.
        bin_busy(C_RELAY, base, base + 4 * MS + 500_000);
        let got = take_bins(t0 + 3, t0 + 5);
        assert_eq!((got[C_RELAY as usize], got[CHANNELS + C_RELAY as usize]), (1_000_000, 500_000));
    }

    /// The timeline's buckets: busy channels as threads at once, events as
    /// how many; from the start, and before the present.
    #[test]
    fn the_timeline_lines() {
        // A frame of 12 ms: translators 2 at once in its first 5 ms, the
        // title's present in its last ms.
        let mut bins = vec![0u32; 12 * CHANNELS];
        for ms in 0..5 {
            bins[ms * CHANNELS + C_LISTS as usize] = 2_000_000;
        }
        bins[11 * CHANNELS + C_PRESENTS as usize] = 1;
        let frame = Frame { spans: Vec::new(), content: [UNKNOWN; CONTENT.len()], bins };
        let w = Window { frames: vec![frame], names: Vec::new(), tsc: 0.0, secs: 5.0, mode: 1 };
        let start = timeline(&w, &[0], 20, false).unwrap();
        assert!(start.contains("translators 2.0 0.0 0.0 -;"), "{start}");
        assert!(start.contains("the title's presents 0.00 0.00 1.00 -;"), "{start}");
        let before = timeline(&w, &[0], 20, true).unwrap();
        assert!(before.contains("translators - 2.0 1.2 0.0;"), "{before}");
        assert!(before.contains("the title's presents - 0.00 0.00 1.00;"), "{before}");
        assert!(timeline(&w, &[], 20, false).is_none());
    }

    #[test]
    fn units() {
        assert_eq!(Unit::Mb.of(3 << 20, 0.0), 3.0);
        assert_eq!(Unit::Ns.of(2_500_000, 0.0), 2.5);
        assert_eq!(Unit::Us.of(1500, 0.0), 1.5);
        assert_eq!(Unit::Cycles.of(4_000_000, 4e9), 1.0);
        assert_eq!(Unit::Cycles.of(4_000_000, 0.0), 0.0);
    }
}
