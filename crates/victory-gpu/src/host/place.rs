//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, texture copies out of one, fills taken out of a copy's
/// source ([`Sources`]), and copies (into textures too) out of memory in place
/// ([`shaders_own`]).
pub(super) static STATS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Whether a fill of upload memory behind a copy at its place in the same
/// list, all of whose bytes that copy put, takes them from the copy's source
/// (`VICTORY_PLACED_THROUGH`, on; `0`: from where the copy puts them, as
/// before).
///
/// A list of the title's copies a block of constants (0xb0 to 0x2160 bytes)
/// into a buffer and draws with it: the fill of the constants stands behind
/// the copy, in one list. The copy's destination is declared written by the
/// card while any flight that copied there is in the air, so the fill could
/// not be done on the CPU; and it could not be done on the card either, which
/// does such steps in front of the lists (`card_steps`: "a copy at its place
/// in a list writes what it reads"; a submission is only cut between lists,
/// `VICTORY_PLACED_ORDER`). So the submitting thread stood until every flight
/// had landed: 1.4 times a second, 16 to 32 ms each, 11 s of the 375 of
/// play-20261128-170540 (the largest of its waits; "a copy at its place in a
/// list" in the frame lines).
///
/// Why they are the same bytes: the copy is done in title memory at its place
/// among the submission's steps (once no flight may write source or
/// destination, waited for if a step reads the destination), so a fill behind
/// it reads there what the copy's source held a moment before. The list's
/// steps run in order, and [`Sources`] forgets a copy as soon as a later step
/// of the list writes any of its source or destination in title memory; what
/// shaders write there in the list reaches title memory when it has landed,
/// behind both. A source flights may write keeps the fill waiting, or takes it
/// to the card, as any fill of that memory.
///
/// The wait that is gone had a second effect: with nothing in the air title
/// memory takes the copy at once, and a draw behind it that reads those bytes
/// through another host copy found them ([`others`]). So for the copies
/// fills go through, such a draw waits as the fill did ([`Placed::through`]).
fn through() -> bool {
    crate::toggled!("VICTORY_PLACED_THROUGH")
}

fn meet(a: usize, n: usize, b: usize, m: usize) -> bool {
    a < b + m && b < a + n
}

/// A list's copies at their place (destination, source, bytes; the oldest
/// first) that nothing the list does in title memory since has touched.
#[derive(Default)]
pub(super) struct Sources(Vec<(usize, usize, usize)>);

impl Sources {
    /// The list writes title memory at `[at, at + len)`.
    pub(super) fn written(&mut self, at: usize, len: usize) {
        if !self.0.is_empty() {
            self.0.retain(|&(dst, src, n)| !meet(dst, n, at, len) && !meet(src, n, at, len));
        }
    }

    /// The list may write title memory anywhere.
    pub(super) fn gone(&mut self) {
        self.0.clear();
    }

    /// The list copies at its place.
    fn copied(&mut self, dst: usize, src: usize, len: usize) {
        self.written(dst, len);
        // (What its source was copied from, if that was all a copy's: then
        // that stands for it.)
        let from = self.from(src, len).unwrap_or(src);
        if !meet(dst, len, src, len) && !meet(dst, len, from, len) {
            self.0.push((dst, from, len));
        }
    }

    /// Where `[src, src + len)` was copied from, if one copy put all of it,
    /// and that copy's destination.
    fn put(&self, src: usize, len: usize) -> Option<(usize, usize)> {
        let &(dst, from, n) = self.0.iter().rev().find(|&&(dst, _, n)| meet(dst, n, src, len))?;
        (dst <= src && src + len <= dst + n).then(|| (from + (src - dst), dst))
    }

    /// Where `[src, src + len)` was copied from, if one copy put all of it.
    fn from(&self, src: usize, len: usize) -> Option<usize> {
        self.put(src, len).map(|(from, _)| from)
    }

    /// Where a fill of `[src, src + len)` takes its bytes instead of there,
    /// and the destination of the copy it goes through.
    pub(super) fn of(&self, src: usize, len: usize) -> Option<(usize, usize)> {
        if self.0.is_empty() || len == 0 || !through() {
            return None;
        }
        let put = self.put(src, len)?;
        STATS[4].fetch_add(1, Ordering::Relaxed);
        Some(put)
    }
}

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
    /// A fill of the list behind it took its bytes from the source
    /// ([`Sources::of`]).
    pub(super) through: bool,
}

impl Placed {
    /// Whether its source is read on the CPU when its list is submitted.
    pub(super) fn reads_on_cpu(&self) -> bool {
        self.from.is_some()
    }

    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them, and, if `keep`, the bytes read of the
    /// source (`early::forward`).
    pub(super) fn prepare(&self, free: bool, keep: bool) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        if !free && self.from.is_none() {
            return (None, None);
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        let kept = (keep && self.from.is_some()).then(|| bytes.clone());
        if !free {
            return (None, kept);
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        ((read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes), kept)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a refresh of another host copy of a copy's destination, behind the
/// copy, waits for the flights that keep it out of title memory, as a read on
/// the CPU does (`VICTORY_PLACED_OTHERS=1`; `2`: a refresh waits for whatever
/// shaders of flights in the air write through another host copy, too; off: it
/// does not, as before).
///
/// A copy at its place goes into one host copy of its destination (the
/// innermost buffer's). While flights in the air may write its source or
/// destination, which they do as long as one that copied there before has not
/// landed, title memory takes it only when it lands. A draw behind it that
/// reads the same bytes through another host copy (of another buffer over the
/// same memory, or of a view's own bytes, `crate::shadow::exact`) has that copy
/// brought up to date from title memory, where they are not yet: it reads what
/// stood there before the copy, for as long as the flights are in the air. With
/// none in the air (nothing declared) it reads what the copy put. So does a
/// draw of a later submission while the copy's own flight is in the air
/// ([`early::read_elsewhere`]). Whether the title does that is counted
/// (`VICTORY_EARLY_READS`).
///
/// Why this waits and does not give the reader the bytes on the card: they
/// would have to go into every host copy over the destination. Not declared as
/// written there, the next refresh of that copy may put title memory's older
/// bytes over them while a list that reads them is in the air (the CPU writes
/// a copy with one side at once), and where title memory ends as it was the
/// copy keeps them for good, since nothing differs. Declared, the landing would
/// put the bytes of both copies into title memory, and what a shader made of
/// them in the first (a counter copied to zero and counted up) may end under
/// the second's zeros.
///
/// `VICTORY_PLACED_FORWARD=1` ([`early::forward`]) does give them, for a copy
/// whose source the CPU read, to a reader in the PC's memory, undeclared, after
/// that submission's refreshes: what title memory takes when the flight lands
/// (the bytes that differ from what it held), and only while nothing else in
/// the air writes there. A later submission that brings the same bytes up to
/// date from title memory while the flight is in the air is matched again, and
/// gives them again after its refresh (or waits, before the refresh); between
/// the two a list of the first in the air reads title memory's older bytes.
pub(super) fn others() -> u32 {
    static ON: OnceLock<u32> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_PLACED_OTHERS").ok().as_deref() {
        None | Some("0") => 0,
        Some("2") => 2,
        Some(_) => 1,
    })
}

/// Whether a step of `runs` reads on the CPU what one of their copies at its
/// place, ahead of it, waits for its readers ([`Waits::ForReaders`]) with. (A
/// reader ahead of the copy wants what was there before it, and the steps are
/// done in this order: `VICTORY_PLACED_READERS=0` counts those as well, as
/// before.)
pub(super) fn read_by(runs: &[&HostList], written: &[(usize, usize)]) -> bool {
    read_by_but(runs, written, |_, _| false)
}

/// Whether what is done on the card for a submission in front of its lists
/// ([`card_steps`]) leaves the wait that its copies at their place are due
/// ([`read_by`]) to the CPU's steps that remain (`VICTORY_PLACED_STEPS`, on;
/// `0`: such a submission waits for nothing, as before).
///
/// A fill that the flights are in the way of is done on the card, and with
/// that the submission went on without a wait of any kind. What is done on
/// the card is only compared with what a copy at its place reads and writes,
/// not the steps left to the CPU: of a copy whose source a flight writes, and
/// whose destination none does, a fill, a texture or a step of ours behind it
/// read the destination in title memory, which takes the copy when it lands.
pub(super) fn steps_wait() -> bool {
    crate::toggled!("VICTORY_PLACED_STEPS")
}

/// [`read_by`] without the steps `done` elsewhere (the list, the place in it).
pub(super) fn read_by_but(runs: &[&HostList], written: &[(usize, usize)], done: impl Fn(&HostList, usize) -> bool) -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    let all = *ALL.get_or_init(|| std::env::var_os("VICTORY_PLACED_READERS").is_some_and(|v| v == "0"));
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    // The copies so far whose readers wait, each with its host copy, where
    // a refresh of another one is a reader too ([`others`], and those a
    // fill went through).
    let mut put: Vec<(usize, usize, usize)> = Vec::new();
    let others = others() > 0;
    let waits = |p: &Placed| matches!(p.waits(written), Waits::ForReaders);
    if all {
        for list in runs {
            let steps = &list.deferred().copies;
            let placed = steps.iter().filter_map(|s| if let Step::Placed(p) = s { Some(p) } else { None });
            let placed: Vec<_> = placed.filter(|p| waits(p)).map(|p| (p.dst, p.dst + p.len)).collect();
            join_ranges(&mut ranges, placed);
        }
    }
    runs.iter().any(|list| {
        list.deferred().copies.iter().enumerate().any(|(i, step)| {
            if done(list, i) {
                return false;
            }
            // What reads, by kind ([`READERS`]).
            let (read, kind) = match step {
                Step::Placed(p) => {
                    let read = p.from.is_some() && touches(&ranges, p.src, p.src + p.len);
                    let kept = waits(p);
                    if !all && kept {
                        join_ranges(&mut ranges, [(p.dst, p.dst + p.len)]);
                    }
                    if (others || p.through) && kept {
                        put.push((p.dst, p.len, std::sync::Arc::as_ptr(&p.shadow) as usize));
                    }
                    (read, 0)
                }
                _ if ranges.is_empty() => (false, 0),
                Step::Refresh(shadow, at, len) if !put.is_empty() => {
                    let own = std::sync::Arc::as_ptr(shadow) as usize;
                    (put.iter().any(|&(dst, n, s)| s != own && meet(dst, n, *at, *len)), 5)
                }
                &Step::Copy(_, src, len) => (touches(&ranges, src, src + len), 1),
                &Step::Fill(_, src, len, _) => (touches(&ranges, src, src + len), 2),
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    (touches(&ranges, at, at + len), 3)
                }
                Step::Host(_, (from, to)) => (touches(&ranges, *from, *to), 4),
                _ => (false, 0),
            };
            #[cfg(feature = "diagnostics")]
            if read {
                READERS[kind].fetch_add(1, Ordering::Relaxed);
            }
            let _ = kind;
            read
        })
    })
}

/// Diagnostics: the steps found reading what a copy at its place writes
/// ([`read_by`]) since the last frame line: another such copy, a buffer copy,
/// a fill, a texture, a step of ours, a refresh of another host copy.
#[cfg(feature = "diagnostics")]
pub(super) static READERS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Who asked [`wait_for_all`] for a full wait: a copy at its place, before
/// it; between the two halves of one within a buffer; after it; the source
/// of a copy into a texture at its place (two each); a joint of parts
/// (once, when it is made: `super::joints`, which counts its sends).
#[derive(Clone, Copy)]
pub(super) enum FullWait {
    Before = 0,
    Between = 1,
    After = 2,
    Source = 3,
    Joint = 4,
}

/// Since the last line: full waits recorded by [`wait_for_all`], by
/// [`FullWait`] (upstream `1ee967b` makes the copies' waits scoped; first
/// how many there are).
static FULL_WAITS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// [`FULL_WAITS`], taken. With [`scoped`] on, the scoped barriers' line is
/// written here as well (this is asked once for each frame-rate line).
pub(super) fn full_waits() -> [u64; 5] {
    let full = std::array::from_fn(|i| FULL_WAITS[i].swap(0, Ordering::Relaxed));
    if scoped() {
        scoped_line(&full);
    }
    full
}

/// Whether the waits around a copy at its place are barriers that name what
/// the copy needs ([`Wait`]) instead of full waits
/// (`VICTORY_PLACE_BARRIERS_SCOPED=1`; off: full waits, as before). Only
/// with enhanced barriers: without them the full wait stays as it is.
fn scoped() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACE_BARRIERS_SCOPED"))
}

/// Since the last line, with [`scoped`]: scoped barriers recorded, by
/// [`FullWait`] (joints have none).
static SCOPED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last line, with [`scoped`]: full waits kept because the copy's
/// source is memory in place ([`plan`]; counted in
/// [`FULL_WAITS`] too).
static KEPT_FULL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The line of [`scoped`]: per frame (the title's presents since the last).
fn scoped_line(full: &[u64; 5]) {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = crate::queue::title_presents();
    let frames = now.saturating_sub(LAST.swap(now, Ordering::Relaxed)).max(1) as f64;
    let s: [f64; 4] = std::array::from_fn(|i| SCOPED[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let kept = KEPT_FULL.swap(0, Ordering::Relaxed) as f64 / frames;
    let copies = full[..4].iter().sum::<u64>() as f64 / frames;
    tracing::info!(
        "barriers around copies at their place per frame (VICTORY_PLACE_BARRIERS_SCOPED=1): full waits {copies:.1} (of them \
         {kept:.1} kept for sources in place; joints not counted), scoped barriers {:.1}: before a copy {:.1}, between the halves \
         of one within a buffer {:.1}, after one {:.1}, around the source of a copy into a texture {:.1}",
        s.iter().sum::<f64>(),
        s[0],
        s[1],
        s[2],
        s[3],
    );
}

/// The places of a wait around a copy at its place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Site {
    /// Before a buffer copy ([`HostList::place_copy`]).
    Before,
    /// Between its two halves within one buffer (source to the buffer
    /// between, then that to the destination).
    Between,
    /// After it.
    After,
    /// Before the copy of a texture copy's source into the buffer between
    /// ([`HostList::place_source`]).
    SourceBefore,
    /// After that, before the texture copy reads it.
    SourceAfter,
}

impl Site {
    fn who(self) -> FullWait {
        match self {
            Site::Before => FullWait::Before,
            Site::Between => FullWait::Between,
            Site::After => FullWait::After,
            Site::SourceBefore | Site::SourceAfter => FullWait::Source,
        }
    }

    /// The scoped barrier for it.
    fn scoped(self) -> Wait {
        match self {
            Site::Before | Site::SourceBefore => Wait::IntoCopy,
            Site::Between | Site::SourceAfter => Wait::CopyToCopy,
            Site::After => Wait::OutOfCopy,
        }
    }
}

/// What is recorded at a [`Site`]. All are global barriers (all memory, no
/// layouts): the buffers involved are committed resources that legacy
/// transitions name as well (the buffer between), and global barriers keep
/// those untouched, as the full wait did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wait {
    /// Everything before, done and seen by everything after (all stages, all
    /// access): the full wait.
    Full,
    /// Before a copy: every earlier write of the list that the copy may read
    /// (a shader's unordered access, a copy's or `WriteBufferImmediate`'s
    /// write: copy destination) is done and seen by copies; every earlier
    /// reader of the destination is done before it is written (stages: all,
    /// so nothing that reads or writes a buffer is left out, larp
    /// `c2821e4`). Render target and depth writes are not flushed: neither
    /// lies over a host copy that is not memory in place.
    IntoCopy,
    /// Between two copies, where the first's destination is the second's
    /// source (the buffer between): copies to copies, copy destination to
    /// copy source (and destination, for the halves within one buffer).
    CopyToCopy,
    /// After a copy: what it wrote is seen by whatever reads or writes a
    /// buffer later (vertex, index, constant, shader resource, unordered
    /// access, indirect arguments, predication; copies, a copy destination
    /// that is a copy's source later included; acceleration structure builds
    /// that read geometry; clears of unordered access).
    OutOfCopy,
}

/// The wait at `site`: full unless `on` ([`scoped`]) and the site does not
/// keep it (`keeps_full`: the source is memory in place, over which the
/// title's textures and render targets may lie).
fn plan(on: bool, site: Site, keeps_full: bool) -> Wait {
    if !on || keeps_full { Wait::Full } else { site.scoped() }
}

/// The global barrier of a [`Wait`].
fn global(wait: Wait) -> D3D12_GLOBAL_BARRIER {
    match wait {
        Wait::Full => D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        },
        Wait::IntoCopy => D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_COPY,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS | D3D12_BARRIER_ACCESS_COPY_DEST,
            AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE | D3D12_BARRIER_ACCESS_COPY_DEST,
        },
        Wait::CopyToCopy => D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COPY,
            SyncAfter: D3D12_BARRIER_SYNC_COPY,
            AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
            AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE | D3D12_BARRIER_ACCESS_COPY_DEST,
        },
        Wait::OutOfCopy => D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COPY,
            SyncAfter: D3D12_BARRIER_SYNC_ALL_SHADING
                | D3D12_BARRIER_SYNC_INDEX_INPUT
                | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
                | D3D12_BARRIER_SYNC_COPY
                | D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW
                | D3D12_BARRIER_SYNC_RAYTRACING
                | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
            AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
            AccessAfter: D3D12_BARRIER_ACCESS_VERTEX_BUFFER
                | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER
                | D3D12_BARRIER_ACCESS_INDEX_BUFFER
                | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
                | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT
                | D3D12_BARRIER_ACCESS_PREDICATION
                | D3D12_BARRIER_ACCESS_COPY_SOURCE
                | D3D12_BARRIER_ACCESS_COPY_DEST,
        },
    }
}

/// Whether the card has enhanced barriers.
fn enhanced(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// Records `barrier`; `false` (nothing recorded) without enhanced barriers.
///
/// # Safety
/// An open list.
unsafe fn global_barrier(host: &Host, list: &ID3D12GraphicsCommandList, barrier: D3D12_GLOBAL_BARRIER) -> bool {
    if !enhanced(host) {
        return false;
    }
    let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() else {
        return false;
    };
    let all = [barrier];
    // SAFETY: the caller's.
    unsafe {
        list.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pGlobalBarriers: all.as_ptr(),
            },
        }]);
    }
    true
}

/// The wait at `site` ([`plan`]): a scoped barrier, or [`wait_for_all`]
/// (also where the card has no enhanced barriers, as it is).
///
/// # Safety
/// An open list.
unsafe fn copy_wait(host: &Host, list: &ID3D12GraphicsCommandList, site: Site, keeps_full: bool) {
    let on = scoped();
    let wait = plan(on, site, keeps_full);
    // SAFETY (both): the caller's.
    if wait != Wait::Full && unsafe { global_barrier(host, list, global(wait)) } {
        SCOPED[site.who() as usize].fetch_add(1, Ordering::Relaxed);
        return;
    }
    if on && keeps_full {
        KEPT_FULL.fetch_add(1, Ordering::Relaxed);
    }
    unsafe { wait_for_all(host, list, site.who()) };
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
pub(super) unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList, who: FullWait) {
    FULL_WAITS[who as usize].fetch_add(1, Ordering::Relaxed);
    // SAFETY: the caller's.
    unsafe {
        if global_barrier(host, list, global(Wait::Full)) {
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission. A copy of
/// memory only the GPU uses (`crate::watch::gpu_only`) is all there is of it:
/// title memory there holds nothing current.
///
/// Memory in place (`crate::port`, the title's heap of 32-bit addresses) is
/// the title's own, and shaders write it there: nothing declares that, so a
/// copy out of it that the CPU takes at submission waits for nothing and has
/// what stood there before the submission's own shaders and those in the air.
/// With `VICTORY_PLACED_IN_PLACE=1` the list copies it out of there at its
/// place, as the console does; off by default until a run says how many there
/// are ([`STATS`]).
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    let found = crate::shadow::peek(src as u64, len as u64)?;
    if found.in_place() {
        STATS[5].fetch_add(1, Ordering::Relaxed);
        return in_place().then_some(found);
    }
    (found.written() || found.gpu_only()).then_some(found)
}

/// `VICTORY_PLACED_IN_PLACE=1` ([`shaders_own`]).
fn in_place() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACED_IN_PLACE"))
}

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        // Into memory only the GPU uses: its host copy, made now if there is
        // none yet (a copy into title memory at submission would reach no
        // copy, and nothing brings title memory up there).
        let to = if crate::watch::gpu_only(dst, dst + len) {
            crate::shadow::find(dst as u64, len as u64)
        } else {
            crate::shadow::peek(dst as u64, len as u64)
        };
        // In place by `VICTORY_INPLACE=2`: a buffer the title copies into is
        // let go there (`crate::inplace::copied_into` says why) and is a
        // copy from here on, this copy's destination already. What other
        // memory in place takes (renderer port 1's) is done at submission,
        // as before.
        let to = match to {
            Some(placed) if placed.in_place() => match crate::inplace::copied_into(dst as u64, len as u64) {
                true => crate::shadow::find(dst as u64, len as u64),
                false => Some(placed),
            },
            None => {
                // No copy yet (done at submission, as before): its buffer is
                // not placed when a draw asks for it.
                crate::inplace::copied_into(dst as u64, len as u64);
                None
            }
            to => to,
        };
        let Some(to) = to.filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        crate::host::copy_wait::asking(crate::host::copy_wait::Asked::PlacedDestination);
        to.refresh(self, dst as u64, len as u64);
        let _step = self.pass_ours(super::passes::Ours::Placed);
        // A source in place keeps its full wait ([`plan`]).
        let in_place = own.as_ref().is_some_and(|from| from.in_place());
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        unsafe { copy_wait(host, &self.list, Site::Before, in_place) };
        match (&own, &scratch) {
            (Some(from), _) => {
                crate::host::copy_wait::asking(crate::host::copy_wait::Asked::PlacedSource);
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        copy_wait(host, &self.list, Site::Between, false);
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        unsafe { copy_wait(host, &self.list, Site::After, false) };
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
            through: false,
        }));
        // (Memory only the GPU uses holds nothing for a fill on the CPU.)
        if crate::watch::gpu_only(src, src + len) {
            deferred.placed.written(dst, len);
        } else {
            deferred.placed.copied(dst, src, len);
        }
        deferred.title_written();
        self.changed_because(crate::census::why::PLACED);
        true
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        crate::host::copy_wait::asking(crate::host::copy_wait::Asked::PlacedTextureSource);
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        let _step = self.pass_ours(super::passes::Ours::Placed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            copy_wait(host, &self.list, Site::SourceBefore, from.in_place());
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            copy_wait(host, &self.list, Site::SourceAfter, false);
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let buffer = host.uav_buffer(len.next_multiple_of(1 << 16))?;
        name(&buffer, || "bytes between copies".into());
        self.keep(&buffer);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copies at their place, copies on the CPU and fills in random order
    /// over a small memory: what a fill takes is what stands where it asks.
    /// `told`: whether the copies' list is told of what is written.
    /// How many fills took a copy's source, and how many of them wrong.
    fn fills_and_copies(told: bool) -> (usize, usize) {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % n
        };
        let (mut taken, mut wrong) = (0, 0);
        for _ in 0..20000 {
            let mut memory: Vec<u32> = (0..256).map(|i| i as u32).collect();
            let mut sources = Sources::default();
            for _ in 0..12 {
                let n = 1 + next(24);
                let (a, b) = (next(256 - n), next(256 - n));
                match next(4) {
                    0 | 1 if !meet(a, n, b, n) => {
                        memory.copy_within(b..b + n, a);
                        sources.copied(a, b, n);
                    }
                    2 => {
                        (a..a + n).for_each(|k| memory[k] = 1000 + next(1000) as u32);
                        if told {
                            sources.written(a, n);
                        }
                    }
                    _ => {
                        if let Some(from) = sources.from(a, n) {
                            taken += 1;
                            wrong += usize::from(memory[from..from + n] != memory[a..a + n]);
                        }
                    }
                }
            }
        }
        (taken, wrong)
    }

    #[test]
    fn a_fill_out_of_a_copys_source_has_the_copys_bytes() {
        let (taken, wrong) = fills_and_copies(true);
        assert!(taken > 300, "{taken}");
        assert_eq!(wrong, 0);
        // The control: not told of what is written, it goes wrong.
        assert!(fills_and_copies(false).1 > 10);
    }

    #[test]
    fn only_a_fill_of_one_copys_bytes_goes_through_it() {
        let mut s = Sources::default();
        assert_eq!(s.from(0x1000, 0x10), None);
        s.copied(0x1000, 0x8000, 0x100);
        assert_eq!(s.from(0x1000, 0x100), Some(0x8000));
        assert_eq!(s.from(0x1010, 0x20), Some(0x8010));
        assert_eq!(s.from(0x10f0, 0x20), None, "half of it");
        assert_eq!(s.from(0x0ff0, 0x20), None);
        // Two copies side by side: a fill over both is neither's.
        s.copied(0x1100, 0x9000, 0x100);
        assert_eq!(s.from(0x10f0, 0x20), None);
        // A copy of a copy: the first one's source.
        s.copied(0x2000, 0x1020, 0x10);
        assert_eq!(s.from(0x2000, 0x10), Some(0x8020));
        // The source of it written: only what was copied before is known.
        s.written(0x8020, 4);
        assert_eq!((s.from(0x1000, 0x10), s.from(0x2000, 0x10)), (None, None));
        assert_eq!(s.from(0x1100, 0x10), Some(0x9000));
        s.gone();
        assert_eq!(s.from(0x1100, 0x10), None);
        // Onto itself: not kept.
        s.copied(0x3000, 0x3080, 0x100);
        assert_eq!(s.from(0x3000, 0x10), None);
    }

    /// The waits at the sites of one copy, in their order: a copy, one within
    /// a buffer, one into a texture's source.
    fn copy_waits(on: bool, sites: &[Site], in_place: bool) -> Vec<D3D12_GLOBAL_BARRIER> {
        sites
            .iter()
            .map(|&s| global(plan(on, s, in_place && matches!(s, Site::Before | Site::SourceBefore))))
            .collect()
    }

    const COPY: &[Site] = &[Site::Before, Site::After];
    const WITHIN: &[Site] = &[Site::Before, Site::Between, Site::After];
    const SOURCE: &[Site] = &[Site::SourceBefore, Site::SourceAfter];

    fn has_sync(b: D3D12_BARRIER_SYNC, s: D3D12_BARRIER_SYNC) -> bool {
        b.0 & s.0 == s.0
    }

    fn has_access(b: D3D12_BARRIER_ACCESS, a: D3D12_BARRIER_ACCESS) -> bool {
        b.0 & a.0 == a.0
    }

    fn same(a: &D3D12_GLOBAL_BARRIER, b: &D3D12_GLOBAL_BARRIER) -> bool {
        (a.SyncBefore, a.SyncAfter, a.AccessBefore, a.AccessAfter) == (b.SyncBefore, b.SyncAfter, b.AccessBefore, b.AccessAfter)
    }

    #[test]
    fn switch_off_keeps_the_full_waits() {
        let full = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        };
        for sites in [COPY, WITHIN, SOURCE] {
            for in_place in [false, true] {
                let waits = copy_waits(false, sites, in_place);
                assert_eq!(waits.len(), sites.len());
                assert!(waits.iter().all(|w| same(w, &full)));
            }
        }
        // Who is counted, as before.
        let who: Vec<_> = [Site::Before, Site::Between, Site::After, Site::SourceBefore, Site::SourceAfter]
            .map(|s| s.who() as usize)
            .into();
        assert_eq!(who, [0, 1, 2, 3, 3]);
    }

    #[test]
    fn scoped_waits_of_a_copy() {
        let w = copy_waits(true, WITHIN, false);
        // Before: every earlier write (any stage) seen by the copy that reads
        // and writes; nothing about render targets or depth.
        assert!(has_sync(w[0].SyncBefore, D3D12_BARRIER_SYNC_ALL));
        assert_eq!(w[0].SyncAfter, D3D12_BARRIER_SYNC_COPY);
        assert!(has_access(w[0].AccessBefore, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS | D3D12_BARRIER_ACCESS_COPY_DEST));
        assert!(has_access(w[0].AccessAfter, D3D12_BARRIER_ACCESS_COPY_SOURCE | D3D12_BARRIER_ACCESS_COPY_DEST));
        // Between: the first half's destination is the second's source.
        assert_eq!((w[1].SyncBefore, w[1].SyncAfter), (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_COPY));
        assert!(has_access(w[1].AccessBefore, D3D12_BARRIER_ACCESS_COPY_DEST));
        assert!(has_access(w[1].AccessAfter, D3D12_BARRIER_ACCESS_COPY_SOURCE | D3D12_BARRIER_ACCESS_COPY_DEST));
        // None of them flushes render targets or depth, or waits for all.
        for b in &w {
            assert_ne!(b.AccessBefore, D3D12_BARRIER_ACCESS_COMMON);
            assert_ne!(b.AccessAfter, D3D12_BARRIER_ACCESS_COMMON);
            assert_ne!(b.SyncAfter, D3D12_BARRIER_SYNC_ALL);
            let target = D3D12_BARRIER_ACCESS_RENDER_TARGET.0
                | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0
                | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
                | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0;
            assert_eq!((b.AccessBefore.0 | b.AccessAfter.0) & target, 0);
        }
        // A plain copy has the same before and after.
        let c = copy_waits(true, COPY, false);
        assert!(same(&c[0], &w[0]) && same(&c[1], &w[2]));
        // A source in place keeps its full wait before; the rest is scoped.
        let p = copy_waits(true, COPY, true);
        assert_eq!(p[0].AccessBefore, D3D12_BARRIER_ACCESS_COMMON);
        assert!(same(&p[1], &w[2]));
    }

    #[test]
    fn a_destination_is_seen_by_shaders_right_after() {
        let after = global(plan(true, Site::After, false));
        assert_eq!(after.SyncBefore, D3D12_BARRIER_SYNC_COPY);
        assert!(has_access(after.AccessBefore, D3D12_BARRIER_ACCESS_COPY_DEST));
        for s in [
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_SYNC_INDEX_INPUT,
            D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW,
            D3D12_BARRIER_SYNC_RAYTRACING,
            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
        ] {
            assert!(has_sync(after.SyncAfter, s), "{s:?}");
        }
        for a in [
            D3D12_BARRIER_ACCESS_VERTEX_BUFFER,
            D3D12_BARRIER_ACCESS_CONSTANT_BUFFER,
            D3D12_BARRIER_ACCESS_INDEX_BUFFER,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT,
            D3D12_BARRIER_ACCESS_PREDICATION,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        ] {
            assert!(has_access(after.AccessAfter, a), "{a:?}");
        }
    }

    /// A copy's destination is the source of the next (a copy, a texture
    /// copy's source): the first's after and the second's before each carry
    /// copy destination to copy source on copies.
    #[test]
    fn a_copy_chain_destination_to_source() {
        for next in [Site::Before, Site::SourceBefore] {
            let chain = [global(plan(true, Site::After, false)), global(plan(true, next, false))];
            for b in &chain {
                assert!(has_sync(b.SyncBefore, D3D12_BARRIER_SYNC_COPY) || has_sync(b.SyncBefore, D3D12_BARRIER_SYNC_ALL));
                assert!(has_access(b.AccessBefore, D3D12_BARRIER_ACCESS_COPY_DEST));
                assert!(has_sync(b.SyncAfter, D3D12_BARRIER_SYNC_COPY));
                assert!(has_access(b.AccessAfter, D3D12_BARRIER_ACCESS_COPY_SOURCE));
            }
        }
        // The buffer between, read by the texture copy.
        let s = copy_waits(true, SOURCE, false);
        assert_eq!((s[1].SyncBefore, s[1].SyncAfter), (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_COPY));
        assert!(has_access(s[1].AccessBefore, D3D12_BARRIER_ACCESS_COPY_DEST));
        assert!(has_access(s[1].AccessAfter, D3D12_BARRIER_ACCESS_COPY_SOURCE));
    }

    /// Every access a scoped barrier names has a stage of it that does that
    /// access (what the debug layer checks).
    #[test]
    fn scoped_accesses_match_their_stages() {
        let s = |v: &[D3D12_BARRIER_SYNC]| v.iter().fold(0, |m, s| m | s.0);
        let shading = s(&[D3D12_BARRIER_SYNC_ALL_SHADING]);
        let fits: [(D3D12_BARRIER_ACCESS, i32); 9] = [
            (D3D12_BARRIER_ACCESS_VERTEX_BUFFER, shading | s(&[D3D12_BARRIER_SYNC_VERTEX_SHADING])),
            (D3D12_BARRIER_ACCESS_CONSTANT_BUFFER, shading),
            (D3D12_BARRIER_ACCESS_INDEX_BUFFER, s(&[D3D12_BARRIER_SYNC_INDEX_INPUT])),
            (D3D12_BARRIER_ACCESS_SHADER_RESOURCE, shading | s(&[D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE])),
            (D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, shading | s(&[D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW])),
            (D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT, s(&[D3D12_BARRIER_SYNC_EXECUTE_INDIRECT])),
            (D3D12_BARRIER_ACCESS_PREDICATION, s(&[D3D12_BARRIER_SYNC_PREDICATION])),
            (D3D12_BARRIER_ACCESS_COPY_SOURCE, s(&[D3D12_BARRIER_SYNC_COPY])),
            (D3D12_BARRIER_ACCESS_COPY_DEST, s(&[D3D12_BARRIER_SYNC_COPY])),
        ];
        let all = D3D12_BARRIER_SYNC_ALL.0;
        for wait in [Wait::IntoCopy, Wait::CopyToCopy, Wait::OutOfCopy] {
            let b = global(wait);
            for (sync, access) in [(b.SyncBefore, b.AccessBefore), (b.SyncAfter, b.AccessAfter)] {
                let mut left = access.0;
                for (a, stages) in fits {
                    if access.0 & a.0 != 0 {
                        assert!(sync.0 & (stages | all) != 0, "{wait:?}: {a:?} without its stage in {sync:?}");
                        left &= !a.0;
                    }
                }
                assert_eq!(left, 0, "{wait:?}: an access not checked");
            }
        }
    }

    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}
