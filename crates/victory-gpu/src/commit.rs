//! The PC's commit headroom, and what the layer's caches do about it
//! (`VICTORY_COMMIT_VALVE`, on; `0`: caches go by free memory and the card's
//! budget alone, as before).
//!
//! Everything the layer holds counts against the PC's commit limit (its
//! memory plus the page file), the card's own memory too: on the RX 9070
//! XT's driver 1 GiB of buffers in the card's own memory raised the
//! process's private bytes by 1,026 MB and the PC's commit charge by 1,033
//! MB (`tests/allocator_memory.rs`, `commit_by_heap_kind`). When nothing is
//! left to commit every allocation fails, the title's too:
//! play-20261128-120507 had 216 MB left (ours 29,147 MB private, the rest
//! taken by other programs), and the title's file reads then failed with
//! ERROR_NO_SYSTEM_RESOURCES 995 times. Free physical memory says nothing of
//! it: that run had 43 GB free afterwards.
//!
//! The sweep samples the headroom once a second ([`sample`]):
//! - under [`LOW`] (8 GiB; `VICTORY_COMMIT_LOW_MB`) the host textures keep
//!   what is idle for 30 s at most instead of ten minutes; two empty blocks
//!   of textures stay instead of up to 64 (2 GB of blocks of 32 MiB), one of
//!   staging buffers instead of 8 (512 MB), spare scratch chunks up to 128
//!   MB instead of 1 GiB, 16 spare batch buffers instead of 64;
//! - under the floor (4 GiB; `VICTORY_COMMIT_FLOOR_MB`; left again 2 GiB
//!   above it) the valve ([`pressed`], [`valve`]) lets go of every cache
//!   that can be made again: idle windows of title memory and staging
//!   buffers after 2 s, idle host textures after 3 s, every empty block,
//!   spare scratch chunks and batch buffers, finished preludes, the
//!   translating threads' caches of views, and the heap's free pages. It
//!   says so once ([`valve`]), then counts in the memory line.
//!
//! Over the low line nothing changes: kept caches save making and filling
//! things again (a texture remade is an upload; a window, a copy of up to 4
//! MiB), and the valve only acts when the alternative is a failed
//! allocation.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const MIB: u64 = 1 << 20;

/// Whether the headroom is looked at (`VICTORY_COMMIT_VALVE`; `0`: not).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMMIT_VALVE").is_none_or(|v| v != "0"))
}

/// A size in MiB from `name`, or `default` bytes.
fn mib_setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(default, |mb| mb * MIB)
}

/// Under this much commit left the caches of the card's memory keep less
/// (`VICTORY_COMMIT_LOW_MB`, 8192).
pub(crate) const LOW: u64 = 8 << 30;

fn low_line() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| mib_setting("VICTORY_COMMIT_LOW_MB", LOW))
}

/// Under this much commit left the valve lets go of everything that can be
/// made again (`VICTORY_COMMIT_FLOOR_MB`, 4096).
pub(crate) const FLOOR: u64 = 4 << 30;

fn floor() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| mib_setting("VICTORY_COMMIT_FLOOR_MB", FLOOR))
}

/// The valve lets go again only this far above the floor: a value near the
/// floor does not engage it every second.
const AGAIN: u64 = 2 << 30;

/// The last sample: commit left in bytes (`u64::MAX`: none yet).
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);
static PRESSED: AtomicBool = AtomicBool::new(false);
static LOW_NOW: AtomicBool = AtomicBool::new(false);

/// The commit left, in bytes, from Windows.
fn commit_left() -> Option<u64> {
    memory_left().map(|[commit, _]| commit)
}

/// The commit left and the physical memory available, in bytes.
fn memory_left() -> Option<[u64; 2]> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some([m.ullAvailPageFile, m.ullAvailPhys])
}

/// `VICTORY_RAM_LOW_MB=<mb>` (off unless set; 256 or more): while the PC
/// has less physical memory available than this, the caches keep less as
/// under [`LOW`] commit (staging blocks, spare scratch chunks and batch
/// buffers, which are PC memory; empty texture blocks and idle host
/// textures, which are the card's). The valve itself stays the commit's.
/// The walking run had 0.4-0.6 GB available at its worst with 30 GB in use.
fn ram_low_line() -> Option<u64> {
    static BYTES: OnceLock<Option<u64>> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let mb = std::env::var("VICTORY_RAM_LOW_MB").ok()?.trim().parse::<u64>().ok().filter(|&mb| mb >= 256)?;
        tracing::info!(
            "memory: under {mb} MB of physical memory available the caches keep less, as under {} MB of commit left (VICTORY_RAM_LOW_MB)",
            low_line() / MIB
        );
        Some(mb * MIB)
    })
}

/// Whether the caches keep less: under the commit's low line, or under
/// the RAM's (`ram`: [`ram_low_line`], if set).
fn keep_less(commit_left: u64, low: u64, available: u64, ram: Option<u64>) -> bool {
    commit_left < low || ram.is_some_and(|line| available < line)
}

/// Samples taken, and those under [`ram_low_line`].
static RAM_LOW_SAMPLES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether the valve is engaged after a sample of `left` bytes, it having
/// been `was`: under `floor`, and until `floor` + [`AGAIN`].
fn next_pressed(was: bool, left: u64, floor: u64) -> bool {
    if was {
        left < floor + AGAIN
    } else {
        left < floor
    }
}

/// Samples the commit left (the sweep, once a second). A failed query keeps
/// the last state.
pub(crate) fn sample() {
    if !on() {
        return;
    }
    let Some([left, available]) = memory_left() else {
        return;
    };
    HEADROOM.store(left, Relaxed);
    let ram = ram_low_line();
    if ram.is_some() {
        RAM_LOW_SAMPLES[0].fetch_add(1, Relaxed);
        if ram.is_some_and(|line| available < line) {
            RAM_LOW_SAMPLES[1].fetch_add(1, Relaxed);
        }
    }
    LOW_NOW.store(keep_less(left, low_line(), available, ram), Relaxed);
    let was = PRESSED.load(Relaxed);
    let now = next_pressed(was, left, floor());
    if now != was {
        PRESSED.store(now, Relaxed);
        if !now {
            tracing::info!("commit valve released: {} MB left to commit", left / MIB);
        }
    }
}

/// The commit left at the last sample, in bytes.
pub(crate) fn headroom() -> Option<u64> {
    let left = HEADROOM.load(Relaxed);
    (left != u64::MAX).then_some(left)
}

/// Under [`LOW`]: the caches of the card's memory keep less.
pub(crate) fn low() -> bool {
    on() && LOW_NOW.load(Relaxed)
}

/// Under the floor: everything that can be made again goes ([`valve`]).
pub(crate) fn pressed() -> bool {
    on() && PRESSED.load(Relaxed)
}

/// The longest a cache of the card's memory keeps something idle, in
/// milliseconds, given what it would keep it for (`kept`): 30 s under
/// [`LOW`], 3 s under the floor.
pub(crate) fn card_idle_ms(kept: u64) -> u64 {
    if pressed() {
        kept.min(3_000)
    } else if low() {
        kept.min(30_000)
    } else {
        kept
    }
}

/// Engagements of the valve since the start, sweeps it let go at, and the
/// private bytes the process had less right after them (a sum; what goes on
/// the sweep's thread afterwards is not in it).
static ENGAGED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// The heap was last compacted then ([`crate::host::now_ms`]).
static COMPACTED_AT: AtomicU64 = AtomicU64::new(0);
/// The valve was engaged at the last sweep.
static WAS_ENGAGED: AtomicBool = AtomicBool::new(false);

/// The process's private bytes.
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

/// Gives the process heap's free pages back (`HeapCompact`), at most every
/// ten seconds: our own allocations are a few gigabytes of small blocks,
/// and what was freed of them stays committed in the heap's segments.
fn compact_heap() {
    let now = crate::host::now_ms();
    let last = COMPACTED_AT.load(Relaxed);
    if last != 0 && now < last + 10_000 {
        return;
    }
    COMPACTED_AT.store(now.max(1), Relaxed);
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapCompact};
    // SAFETY: the process heap, which lives as long as the process; the
    // call only walks it under its own lock.
    unsafe { HeapCompact(GetProcessHeap(), 0) };
}

/// Each sweep while [`pressed`]: `release` lets go of the caches the
/// caller owns; then the heap's free pages. Said once when the valve first
/// engages, with what it gave back.
pub(crate) fn valve(release: impl FnOnce()) {
    if !pressed() {
        WAS_ENGAGED.store(false, Relaxed);
        return;
    }
    let before = private_bytes();
    release();
    compact_heap();
    let after = private_bytes();
    let given = before.saturating_sub(after);
    ENGAGED[1].fetch_add(1, Relaxed);
    ENGAGED[2].fetch_add(given, Relaxed);
    if !WAS_ENGAGED.swap(true, Relaxed) {
        let n = ENGAGED[0].fetch_add(1, Relaxed) + 1;
        let left = headroom().unwrap_or(0) / MIB;
        if n == 1 {
            tracing::warn!(
                "commit valve (VICTORY_COMMIT_VALVE=0: off): {left} MB left to commit, under the floor of {} MB \
                 (VICTORY_COMMIT_FLOOR_MB): letting go of every cache that can be made again (idle windows and \
                 staging after 2 s, idle host textures after 3 s, empty blocks, spare scratch and batch buffers, \
                 finished preludes, the threads' view caches, the heap's free pages) while under {} MB; this \
                 sweep gave back {} MB private at once (more goes on the sweep's thread); {} MB private now",
                floor() / MIB,
                (floor() + AGAIN) / MIB,
                given / MIB,
                after / MIB,
            );
        } else {
            tracing::info!(
                "commit valve engaged again ({n} times): {left} MB left to commit, {} MB private",
                after / MIB
            );
        }
    }
}

/// The process's own memory from Windows, in bytes: private commit
/// (`PagefileUsage`, the same as `PrivateUsage`), working set, peak working
/// set.
fn process_counters() -> Option<[u64; 3]> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    (unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0)
        .then_some([c.PagefileUsage as u64, c.WorkingSetSize as u64, c.PeakWorkingSetSize as u64])
}

/// Every 30 s (the sweep), in every build: the process's private commit,
/// working set and its peak, and the system's commit left, as Windows says
/// them. Two cheap calls; one line, in the same shape every time, for the
/// scripts that read the logs.
pub(crate) fn process_line() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if (last != 0 && now < last + 30_000) || LAST.compare_exchange(last, now.max(1), Relaxed, Relaxed).is_err() {
        return;
    }
    let Some([private, working, peak]) = process_counters() else {
        return;
    };
    let left = commit_left().unwrap_or(0);
    let card = crate::host::host().and_then(|h| h.video_memory()).map_or(0, |m| m[1]);
    let ram_low = match ram_low_line() {
        Some(line) => format!(
            "; under {} MB of physical memory available (VICTORY_RAM_LOW_MB) at {} of {} samples",
            line / MIB,
            RAM_LOW_SAMPLES[1].load(Relaxed),
            RAM_LOW_SAMPLES[0].load(Relaxed)
        ),
        None => String::new(),
    };
    tracing::info!(
        "process memory: private commit {} MB, working set {} MB (peak {} MB), system commit left {} MB; {}{ram_low}",
        private / MIB,
        working / MIB,
        peak / MIB,
        left / MIB,
        split_words(working, private, card, process_split())
    );
}

/// Of the working set, the private part, and the shared commit (sections:
/// the title's page pool and its other physical pages), in bytes; Windows
/// 10 1809 and later.
fn process_split() -> Option<[u64; 2]> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure the call knows by its
    // size (it starts as `PROCESS_MEMORY_COUNTERS`).
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(), c.cb) } != 0;
    ok.then_some([c.PrivateWorkingSetSize as u64, c.SharedCommitUsage])
}

/// The process line's second half: what of the working set is private and
/// shareable, the shared commit, and how much of the private commit is the
/// card's own memory (`card`: in use by the system's count), which this
/// driver charges to it (the module's header): commit less that is what the
/// PC's memory and page file carry for us.
fn split_words(working: u64, private: u64, card: u64, split: Option<[u64; 2]>) -> String {
    let card_part = format!(
        "of the private commit the card's own memory {} MB, the rest {} MB",
        card / MIB,
        private.saturating_sub(card) / MIB
    );
    match split {
        Some([private_ws, shared_commit]) => format!(
            "working set private {} MB, shareable {} MB (the title's page pool and other sections); shared commit {} MB; {card_part}",
            private_ws / MIB,
            working.saturating_sub(private_ws) / MIB,
            shared_commit / MIB
        ),
        None => card_part,
    }
}

/// For the memory line: the commit left, the lines, and what the valve did.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn line() -> String {
    if !on() {
        return "commit valve off (VICTORY_COMMIT_VALVE=0)".into();
    }
    format!(
        "commit left {} MB (caches of the card's memory keep less under {} MB, the valve lets go of every \
         cache under {} MB); valve engaged {} times, at {} sweeps, {} MB given back at once",
        headroom().map_or(0, |b| b / MIB),
        low_line() / MIB,
        floor() / MIB,
        ENGAGED[0].load(Relaxed),
        ENGAGED[1].load(Relaxed),
        ENGAGED[2].load(Relaxed) / MIB,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// The caches keep less under the commit's low line, and under the RAM's
    /// only where it is set.
    #[test]
    fn the_caches_keep_less_under_either_line() {
        let low = 8 * GIB;
        assert!(keep_less(7 * GIB, low, 10 * GIB, None));
        assert!(!keep_less(25 * GIB, low, GIB / 2, None), "no RAM line set: available memory is not looked at");
        assert!(keep_less(25 * GIB, low, GIB / 2, Some(2 * GIB)));
        assert!(!keep_less(25 * GIB, low, 3 * GIB, Some(2 * GIB)));
    }

    /// The process line's split: the shareable part of the working set is
    /// what is not private, and the card's part of the commit is taken out.
    #[test]
    fn the_process_line_splits_the_working_set_and_the_commit() {
        let words = split_words(20_878 * MIB, 34_796 * MIB, 12_935 * MIB, Some([14_300 * MIB, 7_100 * MIB]));
        assert_eq!(
            words,
            "working set private 14300 MB, shareable 6578 MB (the title's page pool and other sections); shared commit 7100 MB; \
             of the private commit the card's own memory 12935 MB, the rest 21861 MB"
        );
        assert_eq!(split_words(GIB, GIB, 2 * GIB, None), "of the private commit the card's own memory 2048 MB, the rest 0 MB");
    }

    #[test]
    fn the_valve_engages_under_the_floor_and_lets_go_above_it_with_room() {
        let floor = 4 * GIB;
        assert!(!next_pressed(false, 5 * GIB, floor));
        assert!(!next_pressed(false, floor, floor));
        assert!(next_pressed(false, floor - 1, floor));
        // Engaged: stays so until 2 GiB above the floor.
        assert!(next_pressed(true, 5 * GIB, floor));
        assert!(next_pressed(true, 6 * GIB - 1, floor));
        assert!(!next_pressed(true, 6 * GIB, floor));
    }
}
