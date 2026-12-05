//! Counters only (round 15, E1 a and E5 a): the buffers shared with the card
//! that [`super::Host::shared_buffer_for`] made, by who asked, and the copies
//! of title memory into ours ([`super::copy_mapped`]) by their size.
//!
//! Both go on the long-frame line and on the frame line's "copies by kind"
//! (`crate::shadow::kinds_line`). The counters only count up from the start;
//! each line takes what they gained since it last looked.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Who asked for a buffer shared with the card
/// ([`super::Host::shared_buffer_as`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedFor {
    /// A window of title memory outside buffers (the buffer shaders read,
    /// or the CPU's side of one on the card).
    Window,
    /// A title buffer's copy (or the CPU's side of one on the card).
    Buffer,
    /// Title memory by address (arenas, by-address copies and their sides).
    ByAddress,
    /// A host list's own upload of a copy (`HostList::upload`).
    Upload,
    /// A buffer view's own bytes (`crate::shadow::exact`).
    View,
    /// Everything else (tests, read-backs, our small buffers).
    Other,
    /// A window's buffer made ahead for the pool on its kept thread
    /// (`crate::shadow::window_pool_ahead`), not where a window was asked for.
    WindowAhead,
}

/// The kinds of [`SharedFor`].
pub(crate) const KINDS: usize = 7;
const KIND_NAMES: [&str; KINDS] = [
    "windows",
    "title buffers",
    "by address",
    "lists' uploads",
    "views' own bytes",
    "others",
    "windows made ahead for the pool (VICTORY_WINDOW_POOL_AHEAD)",
];

/// Since the start, per [`SharedFor`]: buffers made, microseconds the making
/// took (creation, residency, the wait for the mapping, the map), bytes.
static MADE: [[AtomicU64; 3]; KINDS] = [const { [const { AtomicU64::new(0) }; 3] }; KINDS];

/// Since the start: windows' buffers the system did not zero
/// (`VICTORY_WINDOW_NOT_ZEROED=1`) that we zeroed instead, and the
/// microseconds that took (inside [`MADE`]'s).
static ZEROED_OURS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A buffer of `bytes` made for `kind` in `us` microseconds.
pub(crate) fn made(kind: SharedFor, us: u64, bytes: u64) {
    let c = &MADE[kind as usize];
    c[0].fetch_add(1, Relaxed);
    c[1].fetch_add(us, Relaxed);
    c[2].fetch_add(bytes, Relaxed);
}

/// A buffer made without the system's zeroing was zeroed by us in `us`.
pub(crate) fn zeroed_ours(us: u64) {
    ZEROED_OURS[0].fetch_add(1, Relaxed);
    ZEROED_OURS[1].fetch_add(us, Relaxed);
}

/// The size classes of copies: under 64 KiB, to 256 KiB, to 1 MiB, above.
pub(crate) const CLASSES: usize = 4;
const CLASS_NAMES: [&str; CLASSES] = ["under 64 KiB", "64-256 KiB", "256 KiB-1 MiB", "1 MiB and more"];

/// The class of a copy of `len` bytes.
pub(crate) fn class_of(len: usize) -> usize {
    match len {
        0..0x1_0000 => 0,
        0x1_0000..0x4_0000 => 1,
        0x4_0000..0x10_0000 => 2,
        _ => 3,
    }
}

/// Since the start, per class: copies, microseconds, bytes, page faults of
/// the process while they ran ([`faults_on`]; copies of 64 KiB or more).
static COPIES: [[AtomicU64; 4]; CLASSES] = [const { [const { AtomicU64::new(0) }; 4] }; CLASSES];

std::thread_local! {
    /// This thread's small copies not yet added to [`COPIES`]: copies,
    /// microseconds, bytes (thousands a frame on several threads: added
    /// [`SMALL_BATCH`] at a time, not each).
    static SMALL: Cell<[u64; 3]> = const { Cell::new([0; 3]) };
}
const SMALL_BATCH: u64 = 32;

/// Whether the page faults of the process are asked for around each copy of
/// 64 KiB or more (`VICTORY_COPY_FAULTS=1`; off: a system call on each side
/// of every such copy, 1-2 microseconds). Process-wide: the title's threads'
/// faults meanwhile count too.
pub(crate) fn faults_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPY_FAULTS").is_some_and(|v| v == "1"))
}

/// Times a copy of title memory into ours of `len` bytes while it lives.
pub(crate) struct Sized {
    len: usize,
    began: std::time::Instant,
    faults: Option<u32>,
}

impl Sized {
    pub(crate) fn new(len: usize) -> Sized {
        let faults = (len >= 0x1_0000 && faults_on()).then(super::page_faults);
        Sized { len, began: std::time::Instant::now(), faults }
    }
}

impl Drop for Sized {
    fn drop(&mut self) {
        let us = self.began.elapsed().as_micros() as u64;
        let class = class_of(self.len);
        if class == 0 {
            let [n, t, b] = SMALL.get();
            let now = [n + 1, t + us, b + self.len as u64];
            if now[0] >= SMALL_BATCH {
                for (c, v) in COPIES[0].iter().zip(now) {
                    c.fetch_add(v, Relaxed);
                }
                SMALL.set([0; 3]);
            } else {
                SMALL.set(now);
            }
            return;
        }
        let c = &COPIES[class];
        c[0].fetch_add(1, Relaxed);
        c[1].fetch_add(us, Relaxed);
        c[2].fetch_add(self.len as u64, Relaxed);
        if let Some(before) = self.faults {
            c[3].fetch_add(u64::from(super::page_faults().wrapping_sub(before)), Relaxed);
        }
    }
}

/// Since the start (round 16 B 1), per class of the run taken: bytes
/// refreshes took again (pages taken before, the long-frame line's "taken
/// again"), and of them those in pages a DirectStorage read put bytes into
/// after the page was last taken, more than [`crate::streamed::EARLY_US`]
/// before ([`crate::streamed::count_again`]); then all classes' such bytes
/// of reads within that time.
static AGAIN: [AtomicU64; 2 * CLASSES + 1] = [const { AtomicU64::new(0) }; 2 * CLASSES + 1];

/// A run of `bytes` (of [`class_of`] `class`) taken again, `early` of them
/// put there by a read more than 5 ms before, `late` by one within 5 ms.
pub(crate) fn again(class: usize, bytes: usize, early: usize, late: usize) {
    AGAIN[2 * class].fetch_add(bytes as u64, Relaxed);
    if early > 0 {
        AGAIN[2 * class + 1].fetch_add(early as u64, Relaxed);
    }
    if late > 0 {
        AGAIN[2 * CLASSES].fetch_add(late as u64, Relaxed);
    }
}

/// Buffers the pool of let-go buffers gave (`crate::shadow::window_pool_on`)
/// since the start, by who took them: windows, title buffers, views' own
/// bytes.
static POOLED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// A buffer for `kind` came from the pool, not made.
pub(crate) fn pooled(kind: SharedFor) {
    let at = match kind {
        SharedFor::Window | SharedFor::WindowAhead => 0,
        SharedFor::Buffer => 1,
        SharedFor::View => 2,
        _ => return,
    };
    POOLED[at].fetch_add(1, Relaxed);
}

/// Where [`counts`] puts [`AGAIN`], `crate::watch::ask_counts`, [`POOLED`]
/// and `crate::shadow::streamed_counts`.
const AGAIN_AT: usize = 2 * KINDS + 2 + 4 * CLASSES;
const ASK_AT: usize = AGAIN_AT + 2 * CLASSES + 1;
const POOLED_AT: usize = ASK_AT + 6;
const STREAMED_AT: usize = POOLED_AT + 3;
/// How many `crate::shadow::streamed_counts` gives.
pub(crate) const STREAMED: usize = 7;

/// How many counters [`counts`] gives.
pub(crate) const COUNTS: usize = STREAMED_AT + STREAMED;

/// All the counters as they stand: per kind made and microseconds; buffers
/// we zeroed and microseconds; per class copies, microseconds, bytes,
/// faults; then [`AGAIN`], the write watch's askings, [`POOLED`] and the
/// streamed bytes copied ahead.
pub(crate) fn counts() -> [u64; COUNTS] {
    let mut out = [0; COUNTS];
    for (k, c) in MADE.iter().enumerate() {
        out[2 * k] = c[0].load(Relaxed);
        out[2 * k + 1] = c[1].load(Relaxed);
    }
    out[2 * KINDS] = ZEROED_OURS[0].load(Relaxed);
    out[2 * KINDS + 1] = ZEROED_OURS[1].load(Relaxed);
    for (k, c) in COPIES.iter().enumerate() {
        for i in 0..4 {
            out[2 * KINDS + 2 + 4 * k + i] = c[i].load(Relaxed);
        }
    }
    for (i, c) in AGAIN.iter().enumerate() {
        out[AGAIN_AT + i] = c.load(Relaxed);
    }
    out[ASK_AT..ASK_AT + 6].copy_from_slice(&crate::watch::ask_counts());
    for (i, c) in POOLED.iter().enumerate() {
        out[POOLED_AT + i] = c.load(Relaxed);
    }
    out[STREAMED_AT..].copy_from_slice(&crate::shadow::streamed_counts());
    out
}

/// What `d` (what [`counts`] gained, over `frames` frames: 1 for one frame)
/// says: the buffers made by who asked, then the copies by size.
pub(crate) fn text(d: &[u64; COUNTS], frames: f64) -> String {
    let per = |v: u64| v as f64 / frames;
    let made = (0..KINDS)
        .map(|k| format!("{} {:.1} in {:.2} ms", KIND_NAMES[k], per(d[2 * k]), per(d[2 * k + 1]) / 1e3))
        .collect::<Vec<_>>()
        .join(", ");
    let zeroed = format!(
        "of the windows' {:.1} zeroed by us, not the system (VICTORY_WINDOW_NOT_ZEROED={}), {:.2} ms",
        per(d[2 * KINDS]),
        u8::from(super::window_not_zeroed()),
        per(d[2 * KINDS + 1]) / 1e3
    );
    let copies = (0..CLASSES)
        .map(|k| {
            let c = &d[2 * KINDS + 2 + 4 * k..2 * KINDS + 6 + 4 * k];
            let faults = if k == 0 {
                String::new()
            } else if faults_on() {
                format!(" {:.0} faults", per(c[3]))
            } else {
                String::new()
            };
            format!("{} {:.1} in {:.2} ms {:.2} MB{faults}", CLASS_NAMES[k], per(c[0]), per(c[1]) / 1e3, per(c[2]) / (1u64 << 20) as f64)
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "shared buffers made by who asked: {made} ({zeroed}); title memory copied into ours by size (all threads): {copies} \
         (page faults of the process inside copies of 64 KiB or more: {}){}",
        if faults_on() { "counted, VICTORY_COPY_FAULTS=1" } else { "not counted, VICTORY_COPY_FAULTS=1 counts them" },
        round16_text(d, frames)
    )
}

/// The round 16 part of [`text`]: the bytes taken again against
/// DirectStorage's reads, the write watch's askings, the pool's takers and
/// the streamed bytes copied ahead.
fn round16_text(d: &[u64; COUNTS], frames: f64) -> String {
    let per = |v: u64| v as f64 / frames;
    let mb = |v: u64| per(v) / (1u64 << 20) as f64;
    let ms = |ns: u64| per(ns) / 1e6;
    let a = &d[AGAIN_AT..AGAIN_AT + 2 * CLASSES + 1];
    let (all, early) = (0..CLASSES).fold((0, 0), |s, k| (s.0 + a[2 * k], s.1 + a[2 * k + 1]));
    let share = if all == 0 { 0.0 } else { 100.0 * early as f64 / all as f64 };
    let by_class = (0..CLASSES)
        .map(|k| format!("{} {:.2} of {:.2} MB", CLASS_NAMES[k], mb(a[2 * k + 1]), mb(a[2 * k])))
        .collect::<Vec<_>>()
        .join(", ");
    let k = &d[ASK_AT..ASK_AT + 6];
    let p = &d[POOLED_AT..POOLED_AT + 3];
    let s = &d[STREAMED_AT..STREAMED_AT + STREAMED];
    format!(
        "; taken again by refreshes {:.2} MB, of it in pages a DirectStorage read put bytes into after their last take more than \
         5 ms before {:.2} MB ({share:.0} %), within 5 ms {:.2} MB, by size: {by_class}; the write watch: the lane's askings for a \
         submission {:.1} in {:.2} ms, the kernel asked on the lane {:.1} times in {:.2} ms, on all threads {:.1} in {:.2} ms; \
         buffers taken from the pool: windows {:.1}, title buffers {:.1}, views' own bytes {:.1}; streamed bytes copied ahead \
         (VICTORY_COPY_AHEAD={}): {:.1} handed over, {:.1} copied, {:.2} MB in {:.2} ms of the kept threads, {:.1} left to the \
         refresh that was in the window, {:.1} not handed over (not a plain window, or another copy ahead pending), {:.1} taken \
         back by a refresh before begun",
        mb(all),
        mb(early),
        mb(a[2 * CLASSES]),
        per(k[0]),
        ms(k[1]),
        per(k[2]),
        ms(k[3]),
        per(k[4]),
        ms(k[5]),
        per(p[0]),
        per(p[1]),
        per(p[2]),
        u8::from(crate::shadow::copy_streamed_on()),
        per(s[0]),
        per(s[1]),
        mb(s[2]),
        per(s[3]) / 1e3,
        per(s[4]),
        per(s[5]),
        per(s[6]),
    )
}

/// For the frame line's "copies by kind": [`text`] of what the counters
/// gained since its last call, per frame.
pub(crate) fn line_part(frames: f64) -> String {
    static LAST: Mutex<[u64; COUNTS]> = Mutex::new([0; COUNTS]);
    let now = counts();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let d: [u64; COUNTS] = std::array::from_fn(|i| now[i].saturating_sub(last[i]));
    *last = now;
    text(&d, frames.max(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_go_to_their_size_class() {
        assert_eq!(class_of(1), 0);
        assert_eq!(class_of(0xffff), 0);
        assert_eq!(class_of(0x1_0000), 1);
        assert_eq!(class_of(0x3_ffff), 1);
        assert_eq!(class_of(0x4_0000), 2);
        assert_eq!(class_of(0xf_ffff), 2);
        assert_eq!(class_of(0x10_0000), 3);
        assert_eq!(class_of(64 << 20), 3);
    }

    #[test]
    fn the_text_names_each_kind_and_class_per_frame() {
        let mut d = [0u64; COUNTS];
        // Windows: 4 made in 6 ms over 2 frames.
        d[0] = 4;
        d[1] = 6000;
        // Copies of 1 MiB and more: 2 in 3 ms, 4 MiB.
        let big = 2 * KINDS + 2 + 4 * 3;
        d[big] = 2;
        d[big + 1] = 3000;
        d[big + 2] = 4 << 20;
        let t = text(&d, 2.0);
        assert!(t.starts_with("shared buffers made by who asked: windows 2.0 in 3.00 ms, title buffers 0.0 in 0.00 ms, "), "{t}");
        assert!(t.contains("1 MiB and more 1.0 in 1.50 ms 2.00 MB"), "{t}");
    }

    /// Round 16: the bytes taken again against the reads, with the share of
    /// those a copy at the read's completion could have taken, and the write
    /// watch's askings.
    #[test]
    fn the_text_says_what_reads_put_into_pages_taken_again() {
        let mut d = [0u64; COUNTS];
        // 64-256 KiB: 4 MiB taken again, 1 MiB of it read into early; 1 MiB late.
        d[AGAIN_AT + 2] = 4 << 20;
        d[AGAIN_AT + 3] = 1 << 20;
        d[AGAIN_AT + 2 * CLASSES] = 1 << 20;
        // The lane's askings: 3 in 1.5 ms.
        d[ASK_AT] = 3;
        d[ASK_AT + 1] = 1_500_000;
        d[POOLED_AT + 1] = 2;
        let t = text(&d, 1.0);
        assert!(
            t.contains("taken again by refreshes 4.00 MB, of it in pages a DirectStorage read put bytes into after their last take more than 5 ms before 1.00 MB (25 %), within 5 ms 1.00 MB"),
            "{t}"
        );
        assert!(t.contains("64-256 KiB 1.00 of 4.00 MB"), "{t}");
        assert!(t.contains("the lane's askings for a submission 3.0 in 1.50 ms"), "{t}");
        assert!(t.contains("title buffers 2.0"), "{t}");
    }

    #[test]
    fn a_big_copy_is_counted_at_once_and_small_ones_in_batches() {
        let before = counts();
        drop(Sized::new(2 << 20));
        let after = counts();
        let big = 2 * KINDS + 2 + 4 * 3;
        assert!(after[big] > before[big]);
        assert!(after[big + 2] >= before[big + 2] + (2 << 20));
        // A whole batch of small ones from this thread reaches the counters.
        let small = 2 * KINDS + 2;
        let before = counts()[small];
        for _ in 0..SMALL_BATCH {
            drop(Sized::new(100));
        }
        assert!(counts()[small] >= before + 1);
    }
}
