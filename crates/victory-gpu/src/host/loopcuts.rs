//! Diagnostics: the lanes a loop limit cut, per compute program, in an
//! ordinary run (`VICTORY_LOOP_CUTS=1`). Every translated loop counts its
//! iterations per lane and is left at a limit (`victory_shader`'s
//! `lower.rs` `iteration_limit`: a compute loop at 4,096, one that walks a
//! ray-tracing structure at 256); a loop that never meets its own exit runs
//! to the limit in every lane and costs card time for nothing. With the
//! switch every compute program with a loop is translated so that each lane
//! a limit stops adds 1 to a root UAV of its own
//! (`victory_shader::emit::SLOT_LOOP_CUTS`, `count_loop_cuts`), which
//! `draw.rs` points at a dword of the list's counts per dispatch (a place).
//! The counts are copied back at the list's close, read at its reset (it
//! has run), summed per program and written every five seconds per frame,
//! the programs that cut most first, with the limits of their loops.
//!
//! The same counts serve `VICTORY_RT_STAMPS` (`super::rtstamps`): with the
//! stamps alone only the programs that run the node test count, and only
//! their timed dispatches get a place.
//!
//! A list has [`PLACES`] places; a dispatch past them counts into a sink
//! that is not read, and the line says how many did. A program whose
//! counter has no room in the host's root signature is translated without
//! it (`victory_shader::emit`, `emit_program`): the line says how many
//! programs with loops ran uncounted.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::{HostList, host, transition};

/// Places (dwords of counts) per list. A frame has some 1,700 compute
/// dispatches in some 250 lists.
const PLACES: u32 = 4096;

/// Programs the line lists.
const LISTED: usize = 16;

/// Whether every compute program's cut lanes are counted
/// (`VICTORY_LOOP_CUTS=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_LOOP_CUTS"))
}

/// Whether some translation counts the lanes a loop limit stops (this
/// switch's, or the stamps' for the programs that run the node test).
pub(crate) fn counting() -> bool {
    victory_shader::emit::count_loop_cuts() || victory_shader::emit::count_cuts()
}

/// A program as the line names it: as the stamps name it, and the limits of
/// its loops (`256/4096`).
pub(crate) struct Program {
    name: Arc<str>,
    limits: Arc<str>,
}

/// The programs by pipeline.
static PROGRAMS: Mutex<Option<HashMap<usize, Arc<Program>>>> = Mutex::new(None);

/// The program of pipeline `key` (made once per pipeline): named `name`,
/// with the limits of its loops `limits`
/// (`victory_shader::emit::HostShader::loop_limits`).
pub(crate) fn program_of(key: usize, name: impl FnOnce() -> Arc<str>, limits: &[u32]) -> Arc<Program> {
    let mut programs = PROGRAMS.lock().unwrap_or_else(|e| e.into_inner());
    programs
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| Arc::new(Program { name: name(), limits: limits_text(limits).into() }))
        .clone()
}

/// `256/4096`; `?` when the translation did not say (the stamps' counts).
fn limits_text(limits: &[u32]) -> String {
    if limits.is_empty() {
        return "?".to_owned();
    }
    limits.iter().map(u32::to_string).collect::<Vec<_>>().join("/")
}

/// A list's counts, made when a dispatch first counts in it.
struct Made {
    /// In the card's memory: [`PLACES`] dwords and a sink. Common between
    /// the list's runs, unordered access from its first counting dispatch
    /// to its close.
    counts: ID3D12Resource,
    /// Where the places are copied at the close.
    back: ID3D12Resource,
}

/// Zeros the counts start from in each recording: one buffer every list
/// copies from (only read).
fn zeros() -> Option<&'static ID3D12Resource> {
    static ZEROS: OnceLock<Option<ID3D12Resource>> = OnceLock::new();
    ZEROS
        .get_or_init(|| {
            let bytes = u64::from(PLACES) * 4;
            let (zeros, data) = host()?.upload_buffer(bytes)?;
            // SAFETY: the mapping holds `bytes` bytes; nothing reads it yet.
            unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
            Some(zeros)
        })
        .as_ref()
}

/// Per host list: its counts and which program each place counts for.
#[derive(Default)]
pub(crate) struct Noted {
    made: OnceLock<Option<Made>>,
    places: Mutex<Vec<Arc<Program>>>,
    /// This recording zeroed the counts and holds them for unordered
    /// access.
    open: AtomicBool,
    /// Places its close copied back (0: none, or not closed).
    copied: AtomicU32,
    /// Its dispatches past [`PLACES`] (in the sink).
    past: AtomicU64,
}

impl Noted {
    fn made(&self) -> Option<&Made> {
        self.made
            .get_or_init(|| {
                let host = host()?;
                let bytes = u64::from(PLACES) * 4;
                // (Named only by this list, recorded after it is made.)
                let counts = host.later_uav_buffer(bytes + 4)?;
                let back = host.read_back_buffer(bytes)?;
                Some(Made { counts, back })
            })
            .as_ref()
    }
}

impl HostList {
    /// The list's counts, zeroed and held for unordered access by the first
    /// call in a recording.
    fn counts_open(&self) -> Option<&Made> {
        let made = self.loops.made()?;
        let zeros = zeros()?;
        if !self.loops.open.swap(true, Ordering::AcqRel) {
            // SAFETY: an open list; the counts are the list's own, common at
            // the start of every recording; the zeros are only read.
            unsafe {
                self.list.ResourceBarrier(&[transition(
                    &made.counts,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
                self.list.CopyBufferRegion(&made.counts, 0, zeros, 0, u64::from(PLACES) * 4);
                self.list.ResourceBarrier(&[transition(
                    &made.counts,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);
            }
        }
        Some(made)
    }

    /// Where a dispatch of a program that counts the lanes a loop limit
    /// stops counts them without a place of its own: the sink after the
    /// places, never read.
    pub(crate) fn cut_sink(&self) -> Option<u64> {
        let made = self.counts_open()?;
        // SAFETY: a live buffer.
        Some(unsafe { made.counts.GetGPUVirtualAddress() } + 4 * u64::from(PLACES))
    }

    /// A place of its own for a dispatch of `program` about to be recorded:
    /// its index and address. `None` past [`PLACES`] (counted: the line
    /// says so) or without counts.
    pub(crate) fn cut_place(&self, program: Arc<Program>) -> Option<(u32, u64)> {
        let made = self.counts_open()?;
        let mut places = self.loops.places.lock().unwrap_or_else(|e| e.into_inner());
        let at = places.len() as u32;
        if at >= PLACES {
            self.loops.past.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        places.push(program);
        // SAFETY: a live buffer.
        Some((at, unsafe { made.counts.GetGPUVirtualAddress() } + 4 * u64::from(at)))
    }

    /// At the list's close: the places go to the read-back buffer.
    pub(super) fn cuts_close(&self) {
        let Some(made) = self.loops.made.get().and_then(Option::as_ref) else {
            return;
        };
        if !self.loops.open.swap(false, Ordering::AcqRel) {
            return;
        }
        let n = self.loops.places.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
        // SAFETY: an open list; the buffers are the list's own, the counts
        // held for unordered access since `counts_open`.
        unsafe {
            self.list.ResourceBarrier(&[transition(
                &made.counts,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            if n > 0 {
                self.list.CopyBufferRegion(&made.back, 0, &made.counts, 0, u64::from(n) * 4);
            }
            self.list.ResourceBarrier(&[transition(
                &made.counts,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
        self.loops.copied.store(n, Ordering::Release);
    }

    /// At the list's reset (it has run): the counts by place, read (`None`
    /// when none were: no place, or not closed), and with
    /// `VICTORY_LOOP_CUTS` summed by program.
    pub(super) fn cuts_ran(&self) -> Option<Vec<u32>> {
        let places = std::mem::take(&mut *self.loops.places.lock().unwrap_or_else(|e| e.into_inner()));
        // (A recording that was not closed starts the next one from common too.)
        self.loops.open.store(false, Ordering::Release);
        let copied = self.loops.copied.swap(0, Ordering::AcqRel) as usize;
        let past = self.loops.past.swap(0, Ordering::Relaxed);
        // Not copied: no place, or a recording that was not closed (and
        // did not run).
        let n = copied.min(places.len());
        let made = self.loops.made.get().and_then(Option::as_ref).filter(|_| n > 0);
        let counts = made.map(|made| {
            let mut data = std::ptr::null_mut();
            let range = D3D12_RANGE { Begin: 0, End: n * 4 };
            // SAFETY: a read-back buffer the list copied into, and that has
            // run; the words are cleared so a list reset without running
            // again reads none.
            unsafe {
                if made.back.Map(0, Some(&range), Some(&mut data)).is_err() {
                    return None;
                }
                let words = std::slice::from_raw_parts_mut(data.cast::<u32>(), n);
                let read = words.to_vec();
                words.fill(0);
                made.back.Unmap(0, Some(&range));
                Some(read)
            }
        });
        if on() {
            match &counts {
                Some(Some(read)) => add(&places[..n], Some(read.as_slice()), past),
                // Did not read back: said in the line.
                Some(None) => add(&places[..n], None, past),
                // No place: nothing counted in this list.
                None if places.is_empty() => add(&[], None, past),
                // The list did not run.
                None => add(&[], None, 0),
            }
        }
        counts.flatten()
    }
}

/// What the counts read add up to since the last line.
#[derive(Default)]
struct Sums {
    /// Per program name: its loops' limits, dispatches counted and lanes
    /// cut.
    programs: HashMap<Arc<str>, (Arc<str>, u64, u64)>,
    /// Programs with loops dispatched without a counter.
    uncounted: HashSet<Arc<str>>,
    /// Dispatches past [`PLACES`] in a list, not counted.
    past: u64,
    /// Dispatches whose counts did not read back.
    unread: u64,
}

struct Lines {
    sums: Sums,
    since: std::time::Instant,
    frame: u64,
}

static LINES: Mutex<Option<Lines>> = Mutex::new(None);

fn lines() -> std::sync::MutexGuard<'static, Option<Lines>> {
    let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
    lines.get_or_insert_with(|| Lines {
        sums: Sums::default(),
        since: std::time::Instant::now(),
        frame: crate::frame::current(),
    });
    lines
}

/// A dispatch of program `name`, which has loops but no counter (its
/// translation had no room for it): said in the line.
pub(crate) fn not_counted(name: Arc<str>) {
    if let Some(l) = lines().as_mut() {
        l.sums.uncounted.insert(name);
    }
}

/// Adds a list's `places` and their `counts` (`None`: not read back) and
/// its dispatches `past` the places, and writes the line when it is time.
fn add(places: &[Arc<Program>], counts: Option<&[u32]>, past: u64) {
    let mut guard = lines();
    let Some(l) = guard.as_mut() else {
        return;
    };
    sum(&mut l.sums, places, counts, past);
    if l.since.elapsed() < std::time::Duration::from_secs(5) {
        return;
    }
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(l.frame).max(1) as f64;
    let sums = std::mem::take(&mut l.sums);
    l.since = std::time::Instant::now();
    l.frame = frame;
    drop(guard);
    tracing::info!("{}", line(&sums, frames));
}

/// Adds one list's places.
fn sum(s: &mut Sums, places: &[Arc<Program>], counts: Option<&[u32]>, past: u64) {
    s.past += past;
    let Some(counts) = counts else {
        s.unread += places.len() as u64;
        return;
    };
    for (program, &cut) in places.iter().zip(counts) {
        let p = s.programs.entry(program.name.clone()).or_insert_with(|| (program.limits.clone(), 0, 0));
        p.1 += 1;
        p.2 += u64::from(cut);
    }
}

/// The line for `s` over `frames` frames.
fn line(s: &Sums, frames: f64) -> String {
    let per = |n: u64| n as f64 / frames;
    let lanes: u64 = s.programs.values().map(|p| p.2).sum();
    let dispatches: u64 = s.programs.values().map(|p| p.1).sum();
    let mut programs: Vec<(&Arc<str>, &(Arc<str>, u64, u64))> = s.programs.iter().filter(|p| p.1.2 > 0).collect();
    programs.sort_by(|a, b| b.1.2.cmp(&a.1.2).then_with(|| a.0.cmp(b.0)));
    let most: Vec<String> = programs
        .iter()
        .take(LISTED)
        .map(|(name, (limits, n, cut))| format!("{name} {:.1} in {:.1} (limit {limits})", per(*cut), per(*n)))
        .collect();
    let mut text = format!(
        "loop cuts on the card per frame (VICTORY_LOOP_CUTS): {:.1} lanes cut in {:.1} dispatches of {} programs; \
         most: {}; {} programs with loops not counted",
        per(lanes),
        per(dispatches),
        s.programs.len(),
        if most.is_empty() { "none".to_owned() } else { most.join(", ") },
        s.uncounted.len(),
    );
    if s.past > 0 {
        text.push_str(&format!("; {:.1} dispatches past the per-list capacity not counted", per(s.past)));
    }
    if s.unread > 0 {
        text.push_str(&format!("; {:.1} dispatches whose counts did not read back", per(s.unread)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(name: &str, limits: &[u32]) -> Arc<Program> {
        Arc::new(Program { name: name.into(), limits: limits_text(limits).into() })
    }

    #[test]
    fn nothing_cut_says_none() {
        let mut s = Sums::default();
        let a = program("CS_Binning", &[4096]);
        sum(&mut s, &[a.clone(), a], Some(&[0, 0]), 0);
        assert_eq!(
            line(&s, 2.0),
            "loop cuts on the card per frame (VICTORY_LOOP_CUTS): 0.0 lanes cut in 1.0 dispatches of 1 programs; \
             most: none; 0 programs with loops not counted"
        );
        assert_eq!(
            line(&Sums::default(), 1.0),
            "loop cuts on the card per frame (VICTORY_LOOP_CUTS): 0.0 lanes cut in 0.0 dispatches of 0 programs; \
             most: none; 0 programs with loops not counted"
        );
    }

    #[test]
    fn one_program_cut_with_its_limits() {
        let mut s = Sums::default();
        let trace = program("CS_RaytraceVBuffer", &[256, 4096]);
        let other = program("[compute 0123456789abcdef]", &[4096]);
        sum(&mut s, &[trace.clone(), other.clone()], Some(&[3000, 0]), 0);
        sum(&mut s, &[trace], Some(&[1000]), 0);
        s.uncounted.insert("CS_Builder".into());
        assert_eq!(
            line(&s, 2.0),
            "loop cuts on the card per frame (VICTORY_LOOP_CUTS): 2000.0 lanes cut in 1.5 dispatches of 2 programs; \
             most: CS_RaytraceVBuffer 2000.0 in 1.0 (limit 256/4096); 1 programs with loops not counted"
        );
    }

    #[test]
    fn many_programs_most_first_and_sixteen_at_most() {
        let mut s = Sums::default();
        let programs: Vec<Arc<Program>> = (0..20).map(|n| program(&format!("CS_P{n:02}"), &[4096])).collect();
        let counts: Vec<u32> = (0..20).map(|n| 100 * (n + 1)).collect();
        sum(&mut s, &programs, Some(&counts[..]), 0);
        let text = line(&s, 1.0);
        assert!(text.starts_with(
            "loop cuts on the card per frame (VICTORY_LOOP_CUTS): 21000.0 lanes cut in 20.0 dispatches of 20 programs; \
             most: CS_P19 2000.0 in 1.0 (limit 4096), CS_P18 1900.0 in 1.0 (limit 4096), "
        ), "{text}");
        assert!(text.contains("CS_P04 500.0 in 1.0 (limit 4096); 0 programs"), "{text}");
        assert!(!text.contains("CS_P03"), "{text}");
        assert_eq!(text.matches("(limit").count(), 16, "{text}");
    }

    #[test]
    fn dispatches_past_the_places_or_not_read_are_said() {
        let mut s = Sums::default();
        let a = program("CS_A", &[4096]);
        // A full list: its places counted, the rest past them.
        let full = vec![a.clone(); PLACES as usize];
        let ones = vec![1; PLACES as usize];
        sum(&mut s, &full, Some(&ones[..]), 6);
        // A list whose counts did not read back.
        sum(&mut s, &[a.clone(), a], None, 0);
        assert_eq!((s.past, s.unread), (6, 2));
        let text = line(&s, 2.0);
        assert!(
            text.ends_with(
                "; 0 programs with loops not counted; 3.0 dispatches past the per-list capacity not counted; \
                 1.0 dispatches whose counts did not read back"
            ),
            "{text}"
        );
        assert!(text.contains("2048.0 lanes cut in 2048.0 dispatches of 1 programs"), "{text}");
    }

    #[test]
    fn limits_read_as_the_line_says_them() {
        assert_eq!(limits_text(&[256, 4096]), "256/4096");
        assert_eq!(limits_text(&[4096]), "4096");
        assert_eq!(limits_text(&[]), "?");
    }
}
