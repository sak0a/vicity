//! Diagnostics: the card's time in the ray-tracing dispatches, in an
//! ordinary run (`VICTORY_RT_STAMPS=1`). The timing run
//! (`VICTORY_GPU_TIMING`) times every command but runs each list on its own
//! and waits for it, so it is slow and not the frame the game plays; these
//! are two timestamps around each dispatch of a program that reads title
//! memory by address (`crate::memory`): the structure builder's stages and
//! the programs that walk the structures. Read when the list is reset (it
//! has run), summed, and written every five seconds per frame, with the
//! costliest programs.
//!
//! A dispatch's time is from the end of what ran before it to its own end
//! (timestamps are written when the work before them is done), as the
//! timing run's commands are: with the builder's waits between its stages
//! that is its own time; a trace that overlaps the draws before it counts
//! only its tail.
//!
//! The programs that run the ray-tracing node test also count the lanes a
//! loop limit stopped (`victory_shader::emit::count_cuts`, on with the
//! stamps): each timed dispatch adds them up in a dword of its own of the
//! list's counts (`super::loopcuts`, which reads them back), and its pair
//! notes which.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::{HostList, host};

/// Pairs of timestamps per list; dispatches past them are not timed.
const PAIRS: u32 = 1024;

/// Whether the stamps are asked for (`VICTORY_RT_STAMPS=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_RT_STAMPS"))
}

/// What a timed dispatch runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A stage of the structure builder.
    Builder,
    /// A program that reads title memory by address (walks structures),
    /// or traces host structures with ray queries (hardware ray tracing).
    Traces,
    /// Hardware ray tracing (`VICTORY_HW_RT=1`): the host's structure work
    /// of one title build call (`crate::hwrt`): its builds, refits and
    /// copies with what they need (instance remap, input sanitising).
    HostBuild,
}

/// A list's timestamps, made when it first times a dispatch.
struct Made {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
}

/// Per host list: its timestamps and what each pair timed (and the place
/// of the dispatch's count of cut lanes in the list's counts, if it has
/// one, `super::loopcuts`).
#[derive(Default)]
pub(crate) struct Noted {
    made: OnceLock<Option<Made>>,
    marks: Mutex<Vec<(Kind, Arc<str>, Option<u32>)>>,
}

impl Noted {
    fn made(&self) -> Option<&Made> {
        self.made
            .get_or_init(|| {
                let host = host()?;
                let mut heap: Option<ID3D12QueryHeap> = None;
                // SAFETY: plain object creation.
                unsafe {
                    host.device
                        .CreateQueryHeap(
                            &D3D12_QUERY_HEAP_DESC {
                                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                                Count: 2 * PAIRS,
                                NodeMask: 0,
                            },
                            &mut heap,
                        )
                        .ok()?;
                }
                let back = host.read_back_buffer(u64::from(2 * PAIRS) * 8)?;
                Some(Made { heap: heap?, back })
            })
            .as_ref()
    }
}

/// What the stamps read add up to since the last line.
#[derive(Default)]
struct Sums {
    /// Per kind ([`Kind`] order): dispatches and ticks.
    kinds: [(u64, u64); 3],
    /// Per program: its kind, dispatches, ticks and lanes cut at a loop
    /// limit.
    programs: HashMap<Arc<str>, (Kind, u64, u64, u64)>,
    /// Whether lanes cut at a loop limit were counted; how many.
    counted: bool,
    cuts: u64,
    /// Lists whose stamps were read; pairs not written (a list reset
    /// without having run).
    lists: u64,
    unwritten: u64,
    /// Dispatches past [`PAIRS`] in a list, not timed.
    untimed: u64,
}

struct Lines {
    sums: Sums,
    since: std::time::Instant,
    frame: u64,
    ticks_per_ms: f64,
}

static LINES: Mutex<Option<Lines>> = Mutex::new(None);

/// The names programs are summed under, by pipeline.
static NAMES: Mutex<Option<HashMap<usize, Arc<str>>>> = Mutex::new(None);

/// The name `p` is summed under: its program's name in its container, or
/// the pipeline's (made once per pipeline).
pub(crate) fn name_of(key: usize, make: impl FnOnce() -> String) -> Arc<str> {
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    names
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| make().into())
        .clone()
}

impl HostList {
    /// A timestamp ahead of a dispatch of `kind` about to be recorded (with
    /// the stamps on), which counts its cut lanes at `place` of the list's
    /// counts if it has one; the place to pass to [`HostList::rt_end`]
    /// after it.
    pub(crate) fn rt_begin(&self, kind: Kind, name: Arc<str>, place: Option<u32>) -> Option<u32> {
        let made = self.rt.made()?;
        let mut marks = self.rt.marks.lock().unwrap_or_else(|e| e.into_inner());
        let at = marks.len() as u32;
        if at >= PAIRS {
            let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(l) = lines.as_mut() {
                l.sums.untimed += 1;
            }
            return None;
        }
        // SAFETY: an open list and our query heap.
        unsafe { self.list.EndQuery(&made.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * at) };
        marks.push((kind, name, place));
        Some(at)
    }

    /// The timestamp behind the dispatch [`HostList::rt_begin`] placed at `at`.
    pub(crate) fn rt_end(&self, at: Option<u32>) {
        let (Some(at), Some(made)) = (at, self.rt.made.get().and_then(Option::as_ref)) else {
            return;
        };
        // SAFETY: an open list and our query heap.
        unsafe { self.list.EndQuery(&made.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * at + 1) };
    }

    /// At the list's close: the stamps go to the read-back buffer.
    pub(super) fn rt_close(&self) {
        let n = self.rt.marks.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
        let Some(made) = self.rt.made.get().and_then(Option::as_ref) else {
            return;
        };
        if n == 0 {
            return;
        }
        // SAFETY: an open list, our heap and read-back buffer.
        unsafe {
            self.list
                .ResolveQueryData(&made.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2 * n, &made.back, 0)
        };
    }

    /// At the list's reset (it has run): the stamps are read and summed,
    /// with the counts of cut lanes `cuts` the list's counts held by place
    /// (`super::loopcuts`; `None`: none read).
    pub(super) fn rt_ran(&self, cuts: Option<&[u32]>) {
        let marks = std::mem::take(&mut *self.rt.marks.lock().unwrap_or_else(|e| e.into_inner()));
        let Some(made) = self.rt.made.get().and_then(Option::as_ref) else {
            return;
        };
        if marks.is_empty() {
            return;
        }
        let n = 2 * marks.len();
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: n * 8 };
        // SAFETY: a read-back buffer the list resolved into, and that has
        // run; the words are cleared so a list reset without running again
        // reads none.
        let stamps: Vec<u64> = unsafe {
            if made.back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return;
            }
            let words = std::slice::from_raw_parts_mut(data.cast::<u64>(), n);
            let read = words.to_vec();
            words.fill(0);
            made.back.Unmap(0, Some(&range));
            read
        };
        // Each pair's count of cut lanes, when some translation counts
        // them (0 for a dispatch without a place, or with none read).
        let counted = super::loopcuts::counting().then(|| {
            marks
                .iter()
                .map(|m| m.2.and_then(|at| cuts?.get(at as usize).copied()).unwrap_or(0))
                .collect::<Vec<u32>>()
        });
        let marks: Vec<(Kind, Arc<str>)> = marks.into_iter().map(|(kind, name, _)| (kind, name)).collect();
        add(&marks, &stamps, counted.as_deref());
    }
}

/// Adds a list's pairs of `stamps` for `marks` (and its counts of cut
/// lanes, when they are counted), and writes the line when it is time.
fn add(marks: &[(Kind, Arc<str>)], stamps: &[u64], cuts: Option<&[u32]>) {
    let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
    let l = match lines.as_mut() {
        Some(l) => l,
        None => {
            let ticks_per_ms = host()
                // SAFETY: a live queue.
                .and_then(|h| unsafe { h.queue.GetTimestampFrequency() }.ok())
                .map_or(1e5, |f| f as f64 / 1000.0);
            lines.insert(Lines {
                sums: Sums::default(),
                since: std::time::Instant::now(),
                frame: crate::frame::current(),
                ticks_per_ms,
            })
        }
    };
    sum(&mut l.sums, marks, stamps, cuts);
    if l.since.elapsed() < std::time::Duration::from_secs(5) {
        return;
    }
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(l.frame).max(1) as f64;
    let sums = std::mem::take(&mut l.sums);
    let text = line(&sums, frames, l.ticks_per_ms);
    l.since = std::time::Instant::now();
    l.frame = frame;
    drop(lines);
    tracing::info!("{text}");
}

/// Adds one list's pairs.
fn sum(s: &mut Sums, marks: &[(Kind, Arc<str>)], stamps: &[u64], cuts: Option<&[u32]>) {
    s.lists += 1;
    s.counted |= cuts.is_some();
    for (n, ((kind, name), pair)) in marks.iter().zip(stamps.chunks_exact(2)).enumerate() {
        let (start, end) = (pair[0], pair[1]);
        if start == 0 || end < start {
            s.unwritten += 1;
            continue;
        }
        let ticks = end - start;
        let cut = u64::from(cuts.and_then(|c| c.get(n)).copied().unwrap_or(0));
        let k = &mut s.kinds[*kind as usize];
        k.0 += 1;
        k.1 += ticks;
        s.cuts += cut;
        let p = s.programs.entry(name.clone()).or_insert((*kind, 0, 0, 0));
        p.1 += 1;
        p.2 += ticks;
        p.3 += cut;
    }
}

/// The line for `s` over `frames` frames.
fn line(s: &Sums, frames: f64, ticks_per_ms: f64) -> String {
    let ms = |ticks: u64| ticks as f64 / ticks_per_ms / frames;
    let per = |n: u64| n as f64 / frames;
    let mut programs: Vec<(&Arc<str>, &(Kind, u64, u64, u64))> = s.programs.iter().collect();
    programs.sort_by(|a, b| b.1.2.cmp(&a.1.2).then_with(|| a.0.cmp(b.0)));
    let top: Vec<String> = programs
        .iter()
        .take(12)
        .map(|(name, (kind, n, ticks, _))| {
            let k = match kind {
                Kind::Builder => "builder",
                Kind::Traces => "reads",
                Kind::HostBuild => "host structures",
            };
            format!("{name} ({k}) {:.2} ms in {:.1}", ms(*ticks), per(*n))
        })
        .collect();
    // The lanes cut at a loop limit, the programs that cut most first.
    let cuts = if s.counted {
        programs.sort_by(|a, b| b.1.3.cmp(&a.1.3).then_with(|| a.0.cmp(b.0)));
        let most: Vec<String> = programs
            .iter()
            .filter(|p| p.1.3 > 0)
            .take(8)
            .map(|(name, p)| format!("{name} {:.1}", per(p.3)))
            .collect();
        format!(
            "; lanes cut at the loop limit {:.1} per frame; most: {}",
            per(s.cuts),
            if most.is_empty() { "none".to_owned() } else { most.join(", ") }
        )
    } else {
        String::new()
    };
    // Hardware ray tracing: the host's structure work, said only when there
    // was some (without it the line is as before).
    let host = if s.kinds[2].0 > 0 {
        format!(
            ", the host's structure work (hardware ray tracing) {:.2} ms in {:.1} build calls",
            ms(s.kinds[2].1),
            per(s.kinds[2].0)
        )
    } else {
        String::new()
    };
    format!(
        "ray tracing on the card per frame (VICTORY_RT_STAMPS): the structure builder {:.2} ms in {:.1} dispatches, \
         programs reading structures by address {:.2} ms in {:.1}{host}; costliest: {}; ({:.1} lists read, {:.1} pairs not written, \
         {:.1} dispatches past {PAIRS} in a list not timed){cuts}",
        ms(s.kinds[0].1),
        per(s.kinds[0].0),
        ms(s.kinds[1].1),
        per(s.kinds[1].0),
        if top.is_empty() { "none".to_owned() } else { top.join(", ") },
        per(s.lists),
        per(s.unwritten),
        per(s.untimed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_add_up_by_kind_and_program() {
        let builder: Arc<str> = "CS_Refit".into();
        let trace: Arc<str> = "CS_RaytraceVBuffer".into();
        let mut l = Sums::default();
        let marks = [
            (Kind::Builder, builder.clone()),
            (Kind::Traces, trace.clone()),
            (Kind::Builder, builder.clone()),
            (Kind::Traces, trace.clone()),
        ];
        // 100 ticks, 300, 50, and one never written.
        let stamps = [1000, 1100, 1200, 1500, 1500, 1550, 0, 0];
        sum(&mut l, &marks, &stamps, None);
        assert_eq!(l.kinds, [(2, 150), (1, 300), (0, 0)]);
        assert!(!line(&l, 1.0, 100.0).contains("host's structure work"));
        assert_eq!(l.unwritten, 1);
        // 100 ticks a millisecond, over one frame.
        let text = line(&l, 1.0, 100.0);
        assert!(text.contains("builder 1.50 ms in 2.0 dispatches"), "{text}");
        assert!(text.contains("by address 3.00 ms in 1.0"), "{text}");
        // The costliest first.
        let at = |s: &str| text.find(s).unwrap();
        assert!(at("CS_RaytraceVBuffer (reads) 3.00 ms") < at("CS_Refit (builder) 1.50 ms"), "{text}");
        // Cut lanes not counted: nothing said of them.
        assert!(!text.contains("lanes cut"), "{text}");
    }

    #[test]
    fn lanes_cut_at_the_loop_limit_add_up_by_program() {
        let builder: Arc<str> = "CS_Refit".into();
        let trace: Arc<str> = "CS_RaytraceVBuffer".into();
        let shadows: Arc<str> = "CS_RaytraceShadows_Mixed".into();
        let mut l = Sums::default();
        let marks = [
            (Kind::Builder, builder.clone()),
            (Kind::Traces, trace.clone()),
            (Kind::Traces, shadows.clone()),
            (Kind::Traces, trace.clone()),
        ];
        // The last pair never written: its count is not taken.
        let stamps = [1000, 1100, 1200, 1500, 1500, 1550, 0, 0];
        sum(&mut l, &marks, &stamps, Some(&[0, 3000, 500, 7]));
        sum(&mut l, &marks, &stamps, Some(&[0, 1000, 0, 0]));
        assert_eq!(l.cuts, 4500);
        // Over two frames.
        let text = line(&l, 2.0, 100.0);
        assert!(
            text.ends_with(
                "; lanes cut at the loop limit 2250.0 per frame; most: CS_RaytraceVBuffer 2000.0, \
                 CS_RaytraceShadows_Mixed 250.0"
            ),
            "{text}"
        );
        // None cut.
        let mut none = Sums::default();
        sum(&mut none, &marks, &stamps, Some(&[0, 0, 0, 0]));
        let text = line(&none, 1.0, 100.0);
        assert!(text.ends_with("; lanes cut at the loop limit 0.0 per frame; most: none"), "{text}");
    }
}
