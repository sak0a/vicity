//! Streamed geometry on the card (`VICTORY_GEOMETRY_ON_CARD=1`; off by
//! default, and then nothing here runs but one cached switch read).
//!
//! The title's streamed vertex, index, meshlet and instance data lies in its
//! page pool and in the processor's view of its tiled heap (view memory,
//! `crate::inplace::mapped`). Our draws and the hardware ray tracing builds
//! reach it through windows of title memory outside buffers
//! (`crate::shadow::loose`), which are buffers in the PC's memory the card
//! reads over the bus, at every pass that reads the same vertices again
//! (xmem #611 measured 34.7 -> 28.1 ms of card time on an RX 9070 XT over
//! PCIe 3.0 for this, with the title's own buffers copied once to the card).
//!
//! With the switch, a window made over view memory gets a side in the card's
//! memory, as `VICTORY_CARD_WINDOWS_MB` gives every window one: the CPU's
//! side is the window buffer as before, refreshed from title memory by the
//! usual rules (write watching, guards, the page table's remaps), and what a
//! refresh puts there goes to the card's side before the next submission
//! (`Host::card_before`). Shaders and structure builds read the card's side.
//! For geometry that is the asked ranges once; a later send means the title
//! changed bytes that were on the card already (an invalidation), which
//! stays right because it is sent. Private memory (the title's heap, its
//! constant rings and per-frame data) is left as it is: its windows change
//! every frame, and sending them made the submitting thread slower when every
//! window had a card side (jaxe, 57.0 -> 66.2 ms).
//!
//! `VICTORY_GEOMETRY_ON_CARD_MB` (1024): the card bytes at most.
//! `VICTORY_GEOMETRY_ON_CARD_GATE` (88, from 50 to 97): a window gets no card
//! side while the card's memory in use, with it, would pass that share of
//! the budget (textures keep their room).
//!
//! The line, every 5 s (`geometry on card (VICTORY_GEOMETRY_ON_CARD=1)`):
//! windows with a card side and their MB; made and ended since the last
//! line; refused for the cap, for the gate, for want of a buffer (with MB);
//! per frame the MB sent up and in how many ranges, first sends and later
//! sends (invalidations); and the windows over view memory still in the PC's
//! memory, which is what is left of the cost.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use crate::shadow::Shadow;

/// The card bytes at most, unless asked otherwise.
const CAP_MB: u64 = 1024;
/// The share of the card's budget a new card side may fill, in percent.
const GATE: u64 = 88;
/// A card side made but never seen in a window (the window lost a race to
/// another thread's, or its CPU side could not be made) is forgotten after
/// this.
const PENDING_FOR: Duration = Duration::from_secs(10);
/// Between two lines.
const EVERY: Duration = Duration::from_secs(5);

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Whether the switch is on (`VICTORY_GEOMETRY_ON_CARD`, read once).
#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        2 => true,
        1 => false,
        _ => read(),
    }
}

#[cold]
fn read() -> bool {
    let on = crate::switch::on("VICTORY_GEOMETRY_ON_CARD");
    STATE.store(if on { 2 } else { 1 }, Relaxed);
    if on {
        tracing::info!(
            cap_mb = cap() >> 20,
            gate_percent = gate(),
            "geometry on card (VICTORY_GEOMETRY_ON_CARD=1): windows of title memory over view memory (the page pool, the tiled \
             heap's view: streamed vertex, index, meshlet and instance data) get a side in the card's memory; private memory \
             stays in the PC's"
        );
    }
    on
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok())
}

/// `VICTORY_GEOMETRY_ON_CARD_MB` in bytes.
fn cap() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| env_u64("VICTORY_GEOMETRY_ON_CARD_MB").unwrap_or(CAP_MB) << 20)
}

/// `VICTORY_GEOMETRY_ON_CARD_GATE`, percent.
fn gate() -> u64 {
    static GATE_NOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GATE_NOW.get_or_init(|| env_u64("VICTORY_GEOMETRY_ON_CARD_GATE").unwrap_or(GATE).clamp(50, 97))
}

/// Why a window gets no card side.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Refused {
    /// Private memory: not streamed geometry.
    Private,
    /// The cap would be passed.
    Cap,
    /// The card's memory in use would pass the gate.
    Gate,
}

/// Whether a window of `len` bytes gets a card side: `private` (its memory is
/// no view), `held` (bytes the card sides hold now), `cap`, the card's
/// `[budget, in use]` if known, `gate` (percent).
fn admit(private: bool, len: u64, held: u64, cap: u64, card: Option<[u64; 2]>, gate: u64) -> Result<(), Refused> {
    if private {
        return Err(Refused::Private);
    }
    if held.saturating_add(len) > cap {
        return Err(Refused::Cap);
    }
    if let Some([budget, used]) = card
        && used.saturating_add(len) > budget / 100 * gate
    {
        return Err(Refused::Gate);
    }
    Ok(())
}

/// A card side alive in a window.
struct Live {
    window: Weak<Shadow>,
    start: u64,
    len: u64,
    /// Whether anything of it went up yet.
    sent: bool,
}

#[derive(Default)]
struct State {
    /// Card sides made, not yet seen in a window: by the buffer's address,
    /// (window start, bytes, when).
    pending: HashMap<usize, (u64, u64, Instant)>,
    /// By the window's id ([`Shadow::id`]).
    live: HashMap<u64, Live>,
}

impl State {
    fn held(&self) -> u64 {
        self.pending.values().map(|p| p.1).sum::<u64>() + self.live.values().map(|l| l.len).sum::<u64>()
    }
}

static STATE_NOW: Mutex<Option<State>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut s = STATE_NOW.lock().unwrap_or_else(|e| e.into_inner());
    f(s.get_or_insert_with(State::default))
}

/// Whether any card side is alive or pending (a relaxed load: the paths that
/// look look no further when none is).
static ANY: AtomicBool = AtomicBool::new(false);

/// Since the last line: card sides made and their bytes; refused for the cap,
/// the gate, for want of a buffer, and their bytes (each pair); sends: MB,
/// ranges, first sends' bytes, later sends' bytes and how many windows
/// took a later send.
static STATS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];
const MADE: usize = 0;
const CAP_REFUSED: usize = 2;
const GATE_REFUSED: usize = 4;
const NO_BUFFER: usize = 6;
const SENT_BYTES: usize = 8;
const SENT_RANGES: usize = 9;
const FIRST_BYTES: usize = 10;
const LATER_BYTES: usize = 11;
const LATER_WINDOWS: usize = 12;

fn count(at: usize, bytes: u64) {
    STATS[at].fetch_add(1, Relaxed);
    STATS[at + 1].fetch_add(bytes, Relaxed);
}

/// A card side for a new window of title memory `[start, start + len)`, if
/// it is streamed geometry and there is room (`card`: the card's memory as
/// `Host::video_memory` says it; `make`: the buffer). The caller counts the
/// bytes as a window's on the card, and hands the window to [`made`] once it
/// is in the table of windows.
pub(crate) fn card_side(
    start: u64,
    len: u64,
    card: Option<[u64; 4]>,
    make: impl FnOnce() -> Option<ID3D12Resource>,
) -> Option<ID3D12Resource> {
    if !on() || len == 0 {
        return None;
    }
    let private = crate::inplace::mapped(start as usize, len as usize) == crate::inplace::Mapped::Private;
    if private {
        return None;
    }
    let held = with(|s| {
        let now = Instant::now();
        s.pending.retain(|_, p| now.duration_since(p.2) < PENDING_FOR);
        s.held()
    });
    match admit(false, len, held, cap(), card.map(|[budget, used, ..]| [budget, used]), gate()) {
        Ok(()) => {}
        Err(Refused::Cap) => {
            count(CAP_REFUSED, len);
            return None;
        }
        Err(Refused::Gate) => {
            count(GATE_REFUSED, len);
            return None;
        }
        Err(Refused::Private) => return None,
    }
    let Some(buffer) = make() else {
        count(NO_BUFFER, len);
        return None;
    };
    with(|s| s.pending.insert(buffer.as_raw() as usize, (start, len, Instant::now())));
    ANY.store(true, Relaxed);
    count(MADE, len);
    census();
    Some(buffer)
}

/// `window` is in the table of windows: if its card side is one of ours, it
/// is counted alive from now on.
pub(crate) fn made(window: &Arc<Shadow>) {
    if !ANY.load(Relaxed) {
        return;
    }
    let key = window.buffer.as_raw() as usize;
    with(|s| {
        if let Some((start, len, _)) = s.pending.remove(&key) {
            s.live.insert(window.id(), Live { window: Arc::downgrade(window), start, len, sent: false });
        }
    });
}

/// What `Host::card_before` sends to card sides before a submission: the
/// windows of ours among them are counted (bytes, ranges, first or later).
pub(crate) fn sent(dirty: &[(Arc<Shadow>, Vec<(usize, usize)>)]) {
    if !ANY.load(Relaxed) || dirty.is_empty() {
        return;
    }
    with(|s| {
        for (shadow, ranges) in dirty {
            let Some(live) = s.live.get_mut(&shadow.id()) else {
                continue;
            };
            let bytes: u64 = ranges.iter().map(|&(a, b)| b.saturating_sub(a) as u64).sum();
            if bytes == 0 {
                continue;
            }
            STATS[SENT_BYTES].fetch_add(bytes, Relaxed);
            STATS[SENT_RANGES].fetch_add(ranges.len() as u64, Relaxed);
            if live.sent {
                STATS[LATER_BYTES].fetch_add(bytes, Relaxed);
                STATS[LATER_WINDOWS].fetch_add(1, Relaxed);
            } else {
                live.sent = true;
                STATS[FIRST_BYTES].fetch_add(bytes, Relaxed);
            }
        }
    });
}

/// The line's thread, begun with the first card side.
fn census() {
    static BEGUN: std::sync::Once = std::sync::Once::new();
    BEGUN.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-geomcard".into()).spawn(|| {
            let mut frame = crate::frame::current();
            loop {
                std::thread::sleep(EVERY);
                let now = crate::frame::current();
                line(now.saturating_sub(frame).max(1) as f64);
                frame = now;
            }
        });
    });
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1u32 << 20)
}

/// The line over `frames` frames.
fn line(frames: f64) {
    let taken: Vec<u64> = STATS.iter().map(|s| s.swap(0, Relaxed)).collect();
    // The windows alive (those gone are let go, retired with their fences).
    let (alive, alive_bytes, ended, ours) = with(|s| {
        let before = s.live.len();
        s.live.retain(|_, l| l.window.strong_count() > 0);
        let ended = before - s.live.len();
        let ours: std::collections::HashSet<u64> = s.live.values().map(|l| l.start).collect();
        (s.live.len(), s.live.values().map(|l| l.len).sum::<u64>(), ended, ours)
    });
    // The windows over view memory still in the PC's memory.
    let (mut left, mut left_bytes) = (0u64, 0u64);
    for w in crate::shadow::windows_looked() {
        if w.placed || ours.contains(&w.start) {
            continue;
        }
        if crate::inplace::mapped(w.start as usize, w.len as usize) != crate::inplace::Mapped::Private {
            left += 1;
            left_bytes += w.len;
        }
    }
    let per = |n: u64| n as f64 / frames;
    tracing::info!(
        "geometry on card (VICTORY_GEOMETRY_ON_CARD=1): {} windows with a card side, {:.0} MB (cap {} MB, gate {}% of the \
         budget); since the last line made {} ({:.0} MB), ended {}, refused for the cap {} ({:.0} MB), for the gate {} ({:.0} \
         MB), no buffer {}; per frame sent up {:.2} MB in {:.1} ranges, first sends {:.2} MB, later sends (the title changed \
         geometry on the card) {:.3} MB in {:.2} windows; windows over view memory still in the PC's memory: {} ({:.0} MB)",
        alive,
        mb(alive_bytes),
        cap() >> 20,
        gate(),
        taken[MADE],
        mb(taken[MADE + 1]),
        ended,
        taken[CAP_REFUSED],
        mb(taken[CAP_REFUSED + 1]),
        taken[GATE_REFUSED],
        mb(taken[GATE_REFUSED + 1]),
        taken[NO_BUFFER],
        per(taken[SENT_BYTES]) / f64::from(1u32 << 20),
        per(taken[SENT_RANGES]),
        per(taken[FIRST_BYTES]) / f64::from(1u32 << 20),
        per(taken[LATER_BYTES]) / f64::from(1u32 << 20),
        per(taken[LATER_WINDOWS]),
        left,
        mb(left_bytes),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn private_memory_never_goes_to_the_card() {
        assert_eq!(admit(true, MIB, 0, 1024 * MIB, None, 88), Err(Refused::Private));
    }

    #[test]
    fn a_window_goes_while_under_the_cap_and_the_gate() {
        assert_eq!(admit(false, 4 * MIB, 0, 1024 * MIB, Some([14_000 * MIB, 11_000 * MIB]), 88), Ok(()));
        // Exactly at the cap is still room.
        assert_eq!(admit(false, 4 * MIB, 1020 * MIB, 1024 * MIB, None, 88), Ok(()));
        assert_eq!(admit(false, 4 * MIB, 1021 * MIB, 1024 * MIB, None, 88), Err(Refused::Cap));
    }

    #[test]
    fn the_gate_keeps_the_textures_room() {
        // 88 % of 14,000 MiB is 12,320 MiB.
        let budget = 14_000 * MIB;
        assert_eq!(admit(false, 4 * MIB, 0, 1024 * MIB, Some([budget, 12_316 * MIB]), 88), Ok(()));
        assert_eq!(admit(false, 4 * MIB, 0, 1024 * MIB, Some([budget, 12_317 * MIB]), 88), Err(Refused::Gate));
        // Unknown memory: the cap alone.
        assert_eq!(admit(false, 4 * MIB, 0, 1024 * MIB, None, 88), Ok(()));
    }

    #[test]
    fn held_bytes_count_pending_and_live() {
        let mut s = State::default();
        s.pending.insert(1, (0x1000, 4 * MIB, Instant::now()));
        s.live.insert(7, Live { window: Weak::new(), start: 0x2000, len: 2 * MIB, sent: false });
        assert_eq!(s.held(), 6 * MIB);
    }
}
