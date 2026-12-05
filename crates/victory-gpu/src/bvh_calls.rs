//! The title's calls of its ray-tracing structure builder, a line each, in a
//! file (`VICTORY_BVH_CALLS=<file>`): to join offline with a dump of the
//! arenas (`VICTORY_MEMORY_DUMP`, `crate::memory`).
//!
//! Lines are appended (`docs/fork-ray-tracing.md` has their forms): the
//! builds of each batched build and the prebuild calls (`crate::bvh_sizes`,
//! whose wrappers are bound for this too), the copies and rehydrations
//! (`victory-hle`'s `bvh_probe`, likewise), and the ends of the holds on
//! answered compacted-size slots (`crate::bvh_sizes`). Each line begins with
//! its kind, the frame (`crate::frame::current`, the counter
//! `crate::memory` takes its frame from) and the milliseconds since the
//! process began.
//!
//! The lines go through a buffer under a lock, written out by a thread of
//! their own once a second and at exit. Unset, nothing is wrapped for it and
//! the only cost is a load where the wrappers ask [`on`].

use std::io::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The open file, and whether something went in since it was written out.
struct Out {
    file: std::io::BufWriter<std::fs::File>,
    unwritten: bool,
}

static OUT: Mutex<Option<Out>> = Mutex::new(None);

/// Whether the calls are written (`VICTORY_BVH_CALLS=<file>`, and the file
/// could be opened). Opens it the first time.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let Some(path) = std::env::var_os("VICTORY_BVH_CALLS").filter(|p| !p.is_empty()) else {
            return false;
        };
        let path = std::path::PathBuf::from(path);
        match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                let mut file = std::io::BufWriter::with_capacity(1 << 20, file);
                let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let _ = writeln!(file, "run {} {} pid={} unix={started}", crate::frame::current(), ms(), std::process::id());
                *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Out { file, unwritten: true });
                let _ = std::thread::Builder::new().name("victory-bvh-calls".into()).spawn(|| {
                    loop {
                        std::thread::sleep(Duration::from_secs(1));
                        write_out();
                    }
                });
                // SAFETY: registers a function with the host CRT's exit table.
                unsafe { atexit(at_exit) };
                tracing::info!(file = %path.display(), "structure builder: its calls are written to this file (VICTORY_BVH_CALLS)");
                true
            }
            Err(error) => {
                tracing::warn!(%error, file = %path.display(), "structure builder: the file for its calls (VICTORY_BVH_CALLS) could not be opened");
                false
            }
        }
    })
}

unsafe extern "C" {
    fn atexit(f: extern "C" fn()) -> i32;
}

extern "C" fn at_exit() {
    // Not waited for: a thread that ended holding the lock leaves it.
    if let Ok(mut out) = OUT.try_lock()
        && let Some(o) = out.as_mut()
    {
        let _ = o.file.flush();
    }
}

fn write_out() {
    let mut out = OUT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(o) = out.as_mut()
        && o.unwritten
    {
        o.unwritten = false;
        let _ = o.file.flush();
    }
}

/// Milliseconds since the process began: the process's creation time against
/// the system clock once, a monotonic clock from there.
pub fn ms() -> u64 {
    static FROM: OnceLock<(Instant, u64)> = OnceLock::new();
    let (at, before) = *FROM.get_or_init(|| (Instant::now(), since_creation_ms()));
    before + at.elapsed().as_millis() as u64
}

fn since_creation_ms() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let (mut created, mut ended, mut kernel, mut user, mut now) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: our own process; room for the answers.
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut created, &mut ended, &mut kernel, &mut user) == 0 {
            return 0;
        }
        GetSystemTimePreciseAsFileTime(&mut now);
    }
    ticks(now).saturating_sub(ticks(created)) / 10_000
}

/// Appends `<kind> <frame> <ms> <rest>` (when [`on`]).
pub fn say(kind: &str, rest: std::fmt::Arguments) {
    if !on() {
        return;
    }
    let (frame, ms) = (crate::frame::current(), ms());
    let mut out = OUT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(o) = out.as_mut() {
        let _ = writeln!(o.file, "{kind} {frame} {ms} {rest}");
        o.unwritten = true;
    }
}

/// An address as the lines give it: `0x` and hex, `0` for none.
#[derive(Clone, Copy)]
pub struct Hex(pub u64);

impl std::fmt::Display for Hex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == 0 { f.write_str("0") } else { write!(f, "{:#x}", self.0) }
    }
}

/// A copy of a structure (`mode` as D3D12 numbers them: 0 clone, 1 compact,
/// 2 visualization for tools, 3 serialize, 4 deserialize).
pub fn copy(dest: u64, source: u64, mode: u32) {
    say("copy", format_args!("dest={} source={} mode={mode}", Hex(dest), Hex(source)));
}

/// A batch of rehydrations: its size, then each structure's destination,
/// source and the batch's 64-bit value of it (`None`: no array given).
pub fn rehydrate(count: u32, each: &[(u64, u64, Option<u64>)]) {
    say("rehydrate", format_args!("count={count}"));
    for &(dest, source, value) in each {
        match value {
            Some(v) => say("rehydrated", format_args!("{} source={} value={}", Hex(dest), Hex(source), Hex(v))),
            None => say("rehydrated", format_args!("{} source={}", Hex(dest), Hex(source))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_hex_or_zero() {
        assert_eq!(format!("{} {}", Hex(0), Hex(0xd_7374_8c00)), "0 0xd73748c00");
    }

    #[test]
    fn the_clock_starts_with_the_process() {
        let (a, b) = (ms(), ms());
        assert!(b >= a);
    }
}
