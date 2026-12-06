//! The card's time by pass, in an ordinary run (`VICTORY_PASS_STAMPS=1`; off
//! by default; in every build).
//!
//! With the title's waits for the card gone the card itself is the limit
//! (the boat scene, 1440p: 28.5 ms of work a frame, of which the
//! ray-tracing programs are 4 ms), and its spans (`VICTORY_CARD_SPANS`) say
//! only how long whole submissions take. Here a timestamp goes into a list
//! wherever what it does changes, and the time between two stamps is the
//! segment's:
//! - the title's passes: a change of its render targets (a new set of
//!   resources; the pass is known by the number of targets, each one's
//!   format and size, and the depth target's format), and each run of
//!   dispatches of one compute program (known by the program's name as
//!   `VICTORY_RT_STAMPS` prints it). A pass of targets whose draws are none
//!   is shown as "clear only";
//! - each step of ours that is recorded into a list, with a stamp before and
//!   after it, so that its time is not the title pass's around it
//!   ([`Ours`]);
//! - the start and the end of every list, with what the title does before
//!   its first pass ([`Key::Start`]).
//!
//! A timestamp is written when the work before it is done; the work behind it
//! may start before (there is no wait at a stamp), so a segment's time is
//! from the end of what ran before it to its own end, and segments of a
//! list add up to the list's time on the card without overlap.
//!
//! Read when the list is reset (it has run) and written every five seconds
//! per frame, the costliest keys first. Each list has room for a number of
//! stamps ([`MAIN`], [`PRELUDE`], [`APART`]); past it one segment "past a
//! list's cap of stamps" takes the rest of the list, and the line says how
//! many boundaries were not stamped.
//!
//! Off, each place asks one cached switch ([`on`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::HostList;

/// Stamps per host list (the title's lists and our own host lists).
pub(super) const MAIN: u32 = 2048;
/// Stamps per list prelude (each of its recordings: a handful).
pub(super) const PRELUDE: u32 = 64;
/// Stamps per list of ours sent around a submission (the sends to copies in
/// the card's memory, the compare after the lists).
const APART: u32 = 16;

/// Keys the line lists by default.
const LISTED: usize = 16;

/// Keys the line lists (`VICTORY_PASS_STAMPS_LIST`, [`LISTED`], from 1 to
/// 128); the rest is summed by kind after them.
fn listed() -> usize {
    static LISTED_NOW: OnceLock<usize> = OnceLock::new();
    *LISTED_NOW.get_or_init(|| {
        std::env::var("VICTORY_PASS_STAMPS_LIST").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(LISTED).clamp(1, 128)
    })
}

/// Pipeline names a draw pass keeps (more are counted, not named).
const NAMES: usize = 8;

/// Whether the stamps are asked for (`VICTORY_PASS_STAMPS=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PASS_STAMPS"))
}

/// A render target, or the depth target: the view's format and the
/// resource's width and height.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    pub(crate) format: u32,
    pub(crate) width: u64,
    pub(crate) height: u32,
}

/// What a pass of the title draws into.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Targets {
    pub(crate) colours: Vec<Target>,
    pub(crate) depth: Option<Target>,
}

/// Work of ours recorded into a list, each kind under a name of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Ours {
    /// Fills of constant buffers done on the card (`card_steps`).
    Fills,
    /// The title's buffer copies done on the card (`card_steps`).
    CardCopies,
    /// Copies at their place in a list (`place`).
    Placed,
    /// What changed on the CPU's side of copies in the card's memory going
    /// to the card's side, before a submission (`Host::card_before`, `send`,
    /// `upq`).
    Uploads,
    /// The hashes of what just went up (the same list).
    Hashes,
    /// The compare of what shaders may have written, after a submission.
    Compare,
    /// Texture uploads (a list's prelude; zeros of a texture in the list).
    Textures,
    /// Copies between a depth texture and its colour twin.
    Twins,
    /// The pass that draws a depth plane's twin into the plane.
    Plane,
    /// Texture-to-buffer copies of the title read back to its memory.
    ReadBacks,
    /// Textures written by shaders copied back (`crate::texback`).
    TextureBacks,
    /// State changes of a list's prelude.
    Barriers,
    /// The clamps of indirect arguments (`crate::indirect`).
    Clamps,
    /// Copies from a texture the title wrote to the texture that reads the
    /// same memory in another format (`crate::texture::alias`; its stamp
    /// goes in with that file's owner).
    AliasCopies,
    /// Hardware ray tracing: the preparation of a batch of BLAS inputs on
    /// the card (vertex sanitising, index clamps, box copies) and the
    /// barriers that wait for it (`crate::hwrt`).
    Sanitise,
    /// Hardware ray tracing: a wave of BLAS builds (refits among them, and
    /// their postbuild answers).
    BlasBuilds,
    /// Hardware ray tracing: a wave of BLAS refits only.
    BlasRefits,
    /// Hardware ray tracing: a TLAS's instance remap, and the copy back of
    /// its marks.
    TlasRemap,
    /// Hardware ray tracing: a TLAS build, with its postbuild answers.
    TlasBuilds,
    /// The present's copy of the picture into the window's buffer (not the
    /// composition with the interface plane, which has its own way out).
    Present,
    /// Anything else of ours: the stand-in for the indirect light, the light
    /// probe, frame generation's picture, the indirect budget's words.
    Other,
}

impl Ours {
    fn text(self) -> &'static str {
        match self {
            Ours::Fills => "fills on the card",
            Ours::CardCopies => "buffer copies on the card",
            Ours::Placed => "copies at their place",
            Ours::Uploads => "upload copies",
            Ours::Hashes => "hashes of what went up",
            Ours::Compare => "compare of what shaders wrote",
            Ours::Textures => "texture uploads",
            Ours::Twins => "depth twin copies",
            Ours::Plane => "depth plane passes",
            Ours::ReadBacks => "read-back copies",
            Ours::TextureBacks => "texture read-backs",
            Ours::Barriers => "barriers of preludes",
            Ours::Clamps => "indirect argument clamps",
            Ours::AliasCopies => "alias copies",
            Ours::Sanitise => "BLAS input sanitising",
            Ours::BlasBuilds => "BLAS build waves",
            Ours::BlasRefits => "BLAS refit waves",
            Ours::TlasRemap => "TLAS instance remaps",
            Ours::TlasBuilds => "TLAS builds",
            Ours::Present => "present copies",
            Ours::Other => "other of ours",
        }
    }
}

/// What a segment of a list is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// A list's start, up to its first pass.
    Start,
    /// A pass of the title's draws.
    Targets(Arc<Targets>),
    /// Such a pass without a draw (only in the sums).
    Clear(Arc<Targets>),
    /// A run of dispatches of one program.
    Dispatch(Arc<str>),
    /// A step of ours.
    Ours(Ours),
    /// What is left of a list past its stamps.
    Capped,
}

/// A stamp: the segment it begins (`None`: the end of a recording).
#[derive(Debug)]
struct Mark {
    key: Option<Key>,
    /// The mark that began the pass the segment is of (its own if it began
    /// one).
    pass: u32,
    draws: u32,
    dispatches: u32,
    names: Vec<(Arc<str>, u32)>,
}

/// The segment that was open before a step of ours, to go back to.
pub(crate) struct Restore {
    key: Option<Key>,
    pass: u32,
}

/// A list's stamps so far, and what the title has set.
#[derive(Debug, Default)]
struct Recording {
    marks: Vec<Mark>,
    /// The open segment's mark.
    open: Option<usize>,
    /// The open segment goes on with a pass after a step of ours, and holds
    /// no draw or dispatch yet: the title's next work may be another pass.
    resumed: bool,
    /// The title's last pass: its key and the mark that began it.
    title: Option<(Key, u32)>,
    /// The title's targets now: who they are (a hash of the resources) and
    /// their key.
    bound: Option<(u64, Arc<Targets>)>,
    /// Out of room: the open segment is [`Key::Capped`].
    capped: bool,
    /// Boundaries not stamped for want of room.
    dropped: u64,
    /// Stamps resolved into the read-back buffer.
    resolved: usize,
}

impl Recording {
    /// A stamp that begins a segment of `key` (`None`: ends the open one),
    /// of the pass begun at `pass` (`None`: one of its own). Its place, or
    /// `None` without room (the last two places are for [`Key::Capped`] and
    /// the end).
    fn push(&mut self, cap: u32, key: Option<Key>, pass: Option<u32>) -> Option<u32> {
        let at = self.marks.len() as u32;
        let (key, pass) = match key {
            Some(_) if self.capped || at + 2 > cap => {
                self.dropped += 1;
                return None;
            }
            Some(_) if at + 2 == cap => {
                self.capped = true;
                (Some(Key::Capped), None)
            }
            None if at >= cap => {
                self.dropped += 1;
                return None;
            }
            key => (key, pass),
        };
        self.open = key.is_some().then_some(at as usize);
        self.resumed = false;
        self.marks.push(Mark { key, pass: pass.unwrap_or(at), draws: 0, dispatches: 0, names: Vec::new() });
        Some(at)
    }

    fn open_key(&self) -> Option<&Key> {
        self.open.and_then(|i| self.marks[i].key.as_ref())
    }

    /// A recording begins with `key`.
    fn begin(&mut self, cap: u32, key: Key) -> Option<u32> {
        self.title = None;
        self.bound = None;
        self.capped = false;
        self.push(cap, Some(key), None)
    }

    /// The recording ends.
    fn end(&mut self, cap: u32) -> Option<u32> {
        self.open?;
        let at = self.push(cap, None, None);
        self.open = None;
        at
    }

    /// The title's work goes on as `key`; `new`: a pass of its own even if
    /// the title's last was of the same key.
    fn title(&mut self, cap: u32, key: Key, new: bool) -> Option<u32> {
        let same = match &self.title {
            Some((last, pass)) if !new && *last == key => Some(*pass),
            _ => None,
        };
        // What went on after a step of ours held nothing yet: it is this.
        if let (Some(i), true, false) = (self.open, self.resumed, self.capped) {
            let pass = same.unwrap_or(i as u32);
            let mark = &mut self.marks[i];
            mark.key = Some(key.clone());
            mark.pass = pass;
            self.resumed = false;
            self.title = Some((key, pass));
            return None;
        }
        let at = self.push(cap, Some(key.clone()), same);
        if let Some(at) = at {
            self.title = Some((key, same.unwrap_or(at)));
        }
        at
    }

    /// The title set targets: a new pass if they are others.
    fn targets(&mut self, cap: u32, ident: u64, make: impl FnOnce() -> Targets) -> Option<u32> {
        if self.bound.as_ref().is_some_and(|b| b.0 == ident) {
            return None;
        }
        let targets = Arc::new(make());
        self.bound = Some((ident, targets.clone()));
        self.title(cap, Key::Targets(targets), true)
    }

    /// A draw of the title's with the program named `name`.
    fn draw(&mut self, cap: u32, name: Option<Arc<str>>) -> Option<u32> {
        let targets = self.bound.as_ref().map_or_else(|| Arc::new(Targets::default()), |b| b.1.clone());
        let at = match self.open_key() {
            Some(Key::Targets(t)) if Arc::ptr_eq(t, &targets) || **t == *targets => None,
            _ => self.title(cap, Key::Targets(targets), false),
        };
        self.count(true, name);
        at
    }

    /// A dispatch of the title's program `name`.
    fn dispatch(&mut self, cap: u32, name: Arc<str>) -> Option<u32> {
        let at = match self.open_key() {
            Some(Key::Dispatch(n)) if Arc::ptr_eq(n, &name) || *n == name => None,
            _ => self.title(cap, Key::Dispatch(name), false),
        };
        self.count(false, None);
        at
    }

    fn count(&mut self, draw: bool, name: Option<Arc<str>>) {
        let Some(i) = self.open else { return };
        self.resumed = false;
        let mark = &mut self.marks[i];
        if draw {
            mark.draws += 1;
        } else {
            mark.dispatches += 1;
        }
        if let Some(name) = name {
            match mark.names.iter().position(|n| Arc::ptr_eq(&n.0, &name) || n.0 == name) {
                Some(at) => mark.names[at].1 += 1,
                None if mark.names.len() < NAMES => mark.names.push((name, 1)),
                None => {}
            }
        }
    }

    /// A step of ours of `kind` begins: where it goes back to after it
    /// (`None`: nothing to do then: it goes on with a step of the same kind,
    /// or there was no room).
    fn ours(&mut self, cap: u32, kind: Ours) -> (Option<u32>, Option<Restore>) {
        if self.open_key() == Some(&Key::Ours(kind)) {
            return (None, None);
        }
        if self.capped {
            self.dropped += 1;
            return (None, None);
        }
        let restore = Restore {
            key: self.open_key().cloned(),
            pass: self.open.map_or(0, |i| self.marks[i].pass),
        };
        match self.push(cap, Some(Key::Ours(kind)), None) {
            Some(at) => (Some(at), Some(restore)),
            None => (None, None),
        }
    }

    /// The step of ours is done: what was open before it goes on.
    fn back(&mut self, cap: u32, restore: Restore) -> Option<u32> {
        let resumed = !matches!(restore.key, Some(Key::Ours(_)) | None);
        let at = self.push(cap, restore.key, Some(restore.pass));
        if at.is_some() {
            self.resumed = resumed;
        }
        at
    }

    /// The next segment of a list of ours that has no title work.
    fn switch(&mut self, cap: u32, kind: Ours) -> Option<u32> {
        if self.open_key() == Some(&Key::Ours(kind)) {
            return None;
        }
        self.push(cap, Some(Key::Ours(kind)), None)
    }
}

/// A list's timestamps and read-back buffer, made at its first stamp.
struct Made {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
}

// SAFETY: free-threaded D3D12 objects.
unsafe impl Send for Made {}
// SAFETY: as above.
unsafe impl Sync for Made {}

/// A list's stamps (in each host list, one for its prelude, and pooled for
/// our lists sent around a submission).
pub(crate) struct Noted {
    cap: u32,
    made: OnceLock<Option<Made>>,
    rec: Mutex<Recording>,
}

/// The list a stamp goes into: a host list's (held barriers first) or one
/// of ours.
#[derive(Clone, Copy)]
pub(crate) enum Onto<'a> {
    Host(&'a HostList),
    Raw(&'a ID3D12GraphicsCommandList),
}

impl Onto<'_> {
    fn list(&self) -> &ID3D12GraphicsCommandList {
        match self {
            // (Barriers held go first: they are the work before the stamp.)
            Onto::Host(l) => &l.list,
            Onto::Raw(l) => l,
        }
    }
}

impl Noted {
    pub(crate) fn new(cap: u32) -> Self {
        Self { cap, made: OnceLock::new(), rec: Mutex::new(Recording::default()) }
    }

    fn made(&self) -> Option<&Made> {
        self.made
            .get_or_init(|| {
                let host = super::host()?;
                let mut heap: Option<ID3D12QueryHeap> = None;
                // SAFETY: plain object creation.
                unsafe {
                    host.device
                        .CreateQueryHeap(
                            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: self.cap, NodeMask: 0 },
                            &mut heap,
                        )
                        .ok()?;
                }
                let back = host.read_back_buffer(u64::from(self.cap) * 8)?;
                Some(Made { heap: heap?, back })
            })
            .as_ref()
    }

    /// `f` on the recording, and the stamp it asks for into `into`.
    fn with<T>(&self, into: Onto<'_>, f: impl FnOnce(&mut Recording, u32) -> (Option<u32>, T)) -> Option<T> {
        let made = self.made()?;
        let mut rec = self.rec.lock().unwrap_or_else(|e| e.into_inner());
        let (at, out) = f(&mut rec, self.cap);
        if let Some(at) = at {
            // SAFETY: an open list and our heap, `at` inside it.
            unsafe { into.list().EndQuery(&made.heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
        }
        Some(out)
    }

    /// A recording into `into` (open) begins with `key`.
    pub(crate) fn begin(&self, into: Onto<'_>, key: Key) {
        self.with(into, |r, cap| (r.begin(cap, key), ()));
    }

    /// The next segment of a list of ours.
    pub(crate) fn switch(&self, into: Onto<'_>, kind: Ours) {
        self.with(into, |r, cap| (r.switch(cap, kind), ()));
    }

    /// The recording into `into` ends, before its `Close`: its stamps go to
    /// the read-back buffer.
    pub(crate) fn close(&self, into: Onto<'_>) {
        let Some(made) = self.made.get().and_then(Option::as_ref) else {
            return;
        };
        let mut rec = self.rec.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = rec.end(self.cap) {
            // SAFETY: an open list and our heap.
            unsafe { into.list().EndQuery(&made.heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
        }
        let (from, to) = (rec.resolved, rec.marks.len());
        if to > from {
            // SAFETY: an open list, our heap and read-back buffer, the range
            // inside both.
            unsafe {
                into.list().ResolveQueryData(
                    &made.heap,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    from as u32,
                    (to - from) as u32,
                    &made.back,
                    from as u64 * 8,
                )
            };
            rec.resolved = to;
        }
    }

    /// The lists it stamped have run: the stamps are read and summed
    /// (`apart`: lists sent outside a submission's, which the card's spans do
    /// not cover).
    pub(crate) fn ran(&self, apart: bool) {
        let (marks, dropped) = {
            let mut rec = self.rec.lock().unwrap_or_else(|e| e.into_inner());
            let mut marks = std::mem::take(&mut rec.marks);
            // What was never resolved has no stamps to read.
            marks.truncate(rec.resolved);
            let dropped = std::mem::take(&mut rec.dropped);
            *rec = Recording::default();
            (marks, dropped)
        };
        let Some(made) = self.made.get().and_then(Option::as_ref) else {
            return;
        };
        if marks.is_empty() && dropped == 0 {
            return;
        }
        let n = marks.len();
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: n * 8 };
        // SAFETY: a read-back buffer the lists resolved into, and that have
        // run; the words are cleared so that a list reset without running
        // reads none.
        let stamps: Vec<u64> = unsafe {
            if n > 0 {
                if made.back.Map(0, Some(&range), Some(&mut data)).is_err() {
                    return;
                }
                let words = std::slice::from_raw_parts_mut(data.cast::<u64>(), n);
                let read = words.to_vec();
                words.fill(0);
                made.back.Unmap(0, Some(&range));
                read
            } else {
                Vec::new()
            }
        };
        add(&marks, &stamps, dropped, apart);
    }
}

/// A step of ours being recorded: the stamp after it when it goes.
pub(crate) struct Step<'a> {
    at: Option<(&'a Noted, Onto<'a>, Restore)>,
}

impl Drop for Step<'_> {
    fn drop(&mut self) {
        if let Some((noted, into, restore)) = self.at.take() {
            noted.with(into, |r, cap| (r.back(cap, restore), ()));
        }
    }
}

impl Noted {
    /// A step of ours of `kind` is recorded into `into` until the step that
    /// comes back goes.
    pub(crate) fn ours<'a>(&'a self, into: Onto<'a>, kind: Ours) -> Step<'a> {
        let restore = self.with(into, |r, cap| r.ours(cap, kind)).flatten();
        Step { at: restore.map(|restore| (self, into, restore)) }
    }
}

impl HostList {
    /// A step of ours of `kind` is recorded into the list until the step
    /// that comes back goes (with the stamps off, nothing).
    pub(crate) fn pass_ours(&self, kind: Ours) -> Step<'_> {
        if !on() {
            return Step { at: None };
        }
        self.passes.ours(Onto::Host(self), kind)
    }

    /// The title set render targets: resources hashed to `ident`, and what
    /// they are (made only if they are others than before).
    pub(crate) fn pass_targets(&self, ident: u64, make: impl FnOnce() -> Targets) {
        if !on() {
            return;
        }
        self.passes.with(Onto::Host(self), |r, cap| (r.targets(cap, ident, make), ()));
    }

    /// A draw of the title's (`name`: its pipeline's name) is about to be
    /// recorded.
    pub(crate) fn pass_draw(&self, name: impl FnOnce() -> Arc<str>) {
        if !on() {
            return;
        }
        let name = name();
        self.passes.with(Onto::Host(self), |r, cap| (r.draw(cap, Some(name)), ()));
    }

    /// A dispatch of the title's (`name`: its program's name) is about to be
    /// recorded.
    pub(crate) fn pass_dispatch(&self, name: impl FnOnce() -> Arc<str>) {
        if !on() {
            return;
        }
        let name = name();
        self.passes.with(Onto::Host(self), |r, cap| (r.dispatch(cap, name), ()));
    }

    /// The list is open for a new recording.
    pub(super) fn passes_begin(&self) {
        if on() {
            self.passes.begin(Onto::Host(self), Key::Start);
        }
    }

    /// Before the list's `Close`.
    pub(super) fn passes_close(&self) {
        if on() {
            self.passes.close(Onto::Host(self));
        }
    }

    /// At the list's reset (it and its preludes have run).
    pub(super) fn passes_ran(&self) {
        if on() {
            self.passes.ran(false);
            self.prelude_passes.ran(false);
        }
    }
}

/// The name a pipeline's draws or dispatches are summed under: a compute
/// program's name as `VICTORY_RT_STAMPS` prints it; for a draw its pixel
/// program's (or its first stage's), or the stage and hash of an unnamed one.
pub(crate) fn pipeline_name(p: &crate::pipeline::host::HostPipeline) -> Arc<str> {
    p.pass_name
        .get_or_init(|| {
            let stage = p.stages.iter().find(|s| s.shader.stage == "pixel").or_else(|| p.stages.first());
            let Some(stage) = stage else {
                return p.name.chars().take(48).collect::<String>().into();
            };
            match stage.shader.program_name() {
                n if n != "unnamed" => n.into(),
                _ if p.compute => p.name.chars().take(48).collect::<String>().into(),
                _ => format!("{} {}", stage.shader.stage, stage.shader.hash).into(),
            }
        })
        .clone()
}

/// The pooled stamps of our lists sent around a submission.
static POOL: Mutex<Vec<Noted>> = Mutex::new(Vec::new());

/// Stamps for a list of ours sent around a submission (with the stamps on).
pub(super) fn pooled() -> Option<Noted> {
    if !on() {
        return None;
    }
    let taken = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop();
    Some(taken.unwrap_or_else(|| Noted::new(APART)))
}

/// The list those stamped has run (`apart`: sent outside a submission's
/// lists): read, and back to the pool.
pub(super) fn landed(noted: Noted, apart: bool) {
    noted.ran(apart);
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.len() < 64 {
        pool.push(noted);
    }
}

/// What a key adds up to.
#[derive(Debug, Default)]
struct KeySum {
    ticks: u64,
    passes: u64,
    draws: u64,
    dispatches: u64,
    names: HashMap<Arc<str>, u64>,
}

/// What the stamps read add up to since the last line.
#[derive(Debug, Default)]
struct Sums {
    keys: HashMap<Key, KeySum>,
    /// Ticks of lists sent outside a submission's.
    apart: u64,
    /// Lists read; segments whose stamps were not written; boundaries not
    /// stamped for want of room.
    lists: u64,
    unwritten: u64,
    dropped: u64,
}

/// Adds one list's stamps (one per mark).
fn sum(s: &mut Sums, marks: &[Mark], stamps: &[u64], dropped: u64, apart: bool) {
    s.lists += 1;
    s.dropped += dropped;
    // The draws of each pass, by the mark that began it.
    let mut drawn = vec![0u64; marks.len()];
    for m in marks {
        if let Some(d) = drawn.get_mut(m.pass as usize) {
            *d += u64::from(m.draws);
        }
    }
    for (i, m) in marks.iter().enumerate() {
        let Some(key) = &m.key else { continue };
        let (Some(&start), Some(&end)) = (stamps.get(i), stamps.get(i + 1)) else {
            continue;
        };
        if start == 0 || end == 0 || end < start {
            s.unwritten += 1;
            continue;
        }
        let ticks = end - start;
        let shown = match key {
            Key::Targets(t) if drawn.get(m.pass as usize) == Some(&0) => Key::Clear(t.clone()),
            key => key.clone(),
        };
        let k = s.keys.entry(shown).or_default();
        k.ticks += ticks;
        k.passes += u64::from(m.pass as usize == i);
        k.draws += u64::from(m.draws);
        k.dispatches += u64::from(m.dispatches);
        for (name, n) in &m.names {
            *k.names.entry(name.clone()).or_default() += u64::from(*n);
        }
        if apart {
            s.apart += ticks;
        }
    }
}

/// A DXGI format's name (the common ones), or its number.
fn format_name(format: u32) -> std::borrow::Cow<'static, str> {
    const NAMES: [&str; 66] = [
        "UNKNOWN",
        "R32G32B32A32_TYPELESS",
        "R32G32B32A32_FLOAT",
        "R32G32B32A32_UINT",
        "R32G32B32A32_SINT",
        "R32G32B32_TYPELESS",
        "R32G32B32_FLOAT",
        "R32G32B32_UINT",
        "R32G32B32_SINT",
        "R16G16B16A16_TYPELESS",
        "R16G16B16A16_FLOAT",
        "R16G16B16A16_UNORM",
        "R16G16B16A16_UINT",
        "R16G16B16A16_SNORM",
        "R16G16B16A16_SINT",
        "R32G32_TYPELESS",
        "R32G32_FLOAT",
        "R32G32_UINT",
        "R32G32_SINT",
        "R32G8X24_TYPELESS",
        "D32_FLOAT_S8X24_UINT",
        "R32_FLOAT_X8X24_TYPELESS",
        "X32_TYPELESS_G8X24_UINT",
        "R10G10B10A2_TYPELESS",
        "R10G10B10A2_UNORM",
        "R10G10B10A2_UINT",
        "R11G11B10_FLOAT",
        "R8G8B8A8_TYPELESS",
        "R8G8B8A8_UNORM",
        "R8G8B8A8_UNORM_SRGB",
        "R8G8B8A8_UINT",
        "R8G8B8A8_SNORM",
        "R8G8B8A8_SINT",
        "R16G16_TYPELESS",
        "R16G16_FLOAT",
        "R16G16_UNORM",
        "R16G16_UINT",
        "R16G16_SNORM",
        "R16G16_SINT",
        "R32_TYPELESS",
        "D32_FLOAT",
        "R32_FLOAT",
        "R32_UINT",
        "R32_SINT",
        "R24G8_TYPELESS",
        "D24_UNORM_S8_UINT",
        "R24_UNORM_X8_TYPELESS",
        "X24_TYPELESS_G8_UINT",
        "R8G8_TYPELESS",
        "R8G8_UNORM",
        "R8G8_UINT",
        "R8G8_SNORM",
        "R8G8_SINT",
        "R16_TYPELESS",
        "R16_FLOAT",
        "D16_UNORM",
        "R16_UNORM",
        "R16_UINT",
        "R16_SNORM",
        "R16_SINT",
        "R8_TYPELESS",
        "R8_UNORM",
        "R8_UINT",
        "R8_SNORM",
        "R8_SINT",
        "A8_UNORM",
    ];
    match format {
        f if (f as usize) < NAMES.len() => NAMES[f as usize].into(),
        87 => "B8G8R8A8_UNORM".into(),
        88 => "B8G8R8X8_UNORM".into(),
        90 => "B8G8R8A8_TYPELESS".into(),
        91 => "B8G8R8A8_UNORM_SRGB".into(),
        f => format!("format {f}").into(),
    }
}

impl Targets {
    /// "1 target R16G16B16A16_FLOAT 2560x1440 + D32_FLOAT": the formats, one
    /// size where all are alike, the depth target's size where it differs.
    fn text(&self) -> String {
        let size = |t: &Target| format!("{}x{}", t.width, t.height);
        let mut text = match self.colours.len() {
            0 => "no target".to_owned(),
            1 => "1 target ".to_owned(),
            n => format!("{n} targets "),
        };
        if let Some(first) = self.colours.first() {
            let alike = self.colours.iter().all(|t| (t.width, t.height) == (first.width, first.height));
            let each: Vec<String> = self
                .colours
                .iter()
                .map(|t| if alike { format_name(t.format).into_owned() } else { format!("{} {}", format_name(t.format), size(t)) })
                .collect();
            text += &each.join(", ");
            if alike {
                text += &format!(" {}", size(first));
            }
        }
        if let Some(d) = &self.depth {
            text += &format!(" + {}", format_name(d.format));
            if self.colours.first().is_none_or(|t| (t.width, t.height) != (d.width, d.height)) {
                text += &format!(" {}", size(d));
            }
        }
        text
    }
}

impl Key {
    fn text(&self) -> String {
        match self {
            Key::Start => "the title's work before a list's first pass".to_owned(),
            Key::Targets(t) => t.text(),
            Key::Clear(t) => format!("{} (clear only)", t.text()),
            Key::Dispatch(name) => name.to_string(),
            Key::Ours(kind) => format!("ours: {}", kind.text()),
            Key::Capped => "past a list's cap of stamps".to_owned(),
        }
    }
}

/// Text cut to `most` characters.
fn cut(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text.to_owned(),
    }
}

/// The line for `s` over `frames` frames (`working`: the card's working
/// milliseconds per frame by its spans, if they are on).
fn line(s: &Sums, frames: f64, ticks_per_ms: f64, working: Option<f64>) -> String {
    let ms = |ticks: u64| ticks as f64 / ticks_per_ms / frames;
    let per = |n: u64| n as f64 / frames;
    let mut keys: Vec<(&Key, &KeySum)> = s.keys.iter().collect();
    keys.sort_by(|a, b| b.1.ticks.cmp(&a.1.ticks).then_with(|| a.0.text().cmp(&b.0.text())));
    let all: u64 = keys.iter().map(|k| k.1.ticks).sum();
    let passes: u64 = keys.iter().map(|k| k.1.passes).sum();
    let mut by = [0u64; 3];
    for (key, k) in &keys {
        match key {
            Key::Ours(_) => by[0] += k.ticks,
            Key::Targets(_) | Key::Clear(_) => by[1] += k.ticks,
            Key::Dispatch(_) => by[2] += k.ticks,
            Key::Start | Key::Capped => {}
        }
    }
    let mut text = format!(
        "the card's time by pass per frame (VICTORY_PASS_STAMPS=1): stamped {:.2} ms in {:.1} passes; ",
        ms(all),
        per(passes)
    );
    let mut top = Vec::new();
    let mut length = 0;
    let listed = listed();
    // (Some 150 characters an entry: room for more when more are asked.)
    let room = 2_500 * listed.max(LISTED) / LISTED;
    for (key, k) in keys.iter().take(listed) {
        let what = match key {
            Key::Targets(_) | Key::Clear(_) => {
                let mut names: Vec<(&Arc<str>, &u64)> = k.names.iter().collect();
                names.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                let most: Vec<String> = names.iter().take(3).map(|n| cut(n.0, 32)).collect();
                let most = if most.is_empty() { String::new() } else { format!(", most: {}", most.join(", ")) };
                format!(", {:.0} draws: {}{most}", per(k.draws), cut(&key.text(), 110))
            }
            Key::Dispatch(_) => format!(", {:.0} dispatches: {}", per(k.dispatches), cut(&key.text(), 64)),
            _ => format!(": {}", key.text()),
        };
        let entry = format!("{:.2} ms in {:.1} passes{what}", ms(k.ticks), per(k.passes));
        // (The line stays under some 3,000 characters, with 16 entries.)
        if length + entry.len() > room {
            break;
        }
        length += entry.len() + 2;
        top.push(entry);
    }
    text += &if top.is_empty() { "none".to_owned() } else { top.join("; ") };
    // What is not listed, by kind: kinds of draw passes, programs, steps of
    // ours (the title's work before a first pass and what is past a cap are
    // in none).
    let (mut rest, mut kinds) = ([0u64; 3], [0usize; 3]);
    for (key, k) in &keys[top.len()..] {
        let kind = match key {
            Key::Targets(_) | Key::Clear(_) => 0,
            Key::Dispatch(_) => 1,
            Key::Ours(_) => 2,
            Key::Start | Key::Capped => continue,
        };
        rest[kind] += k.ticks;
        kinds[kind] += 1;
    }
    text += &format!(
        "; the rest: {:.2} ms in {} kinds of draws, {:.2} ms in {} programs dispatched, {:.2} ms in {} kinds of ours",
        ms(rest[0]),
        kinds[0],
        ms(rest[1]),
        kinds[1],
        ms(rest[2]),
        kinds[2]
    );
    text += &format!(
        "; of ours in all {:.2} ms, the title's draws {:.2} ms, the title's dispatches {:.2} ms",
        ms(by[0]),
        ms(by[1]),
        ms(by[2])
    );
    if let Some(working) = working {
        // (Our lists sent outside a submission's are not in the spans.)
        text += &format!("; not stamped {:.2} ms", (working - ms(all.saturating_sub(s.apart))).max(0.0));
    }
    text += &format!(
        "; per frame {:.1} lists read, {:.1} segments not written, {:.1} boundaries past a list's cap not stamped",
        per(s.lists),
        per(s.unwritten),
        per(s.dropped)
    );
    // Every kind of ours, however small (the keys listed are the costliest
    // only), so that our share splits by step; costliest first.
    let ours: Vec<String> = keys
        .iter()
        .filter_map(|(key, k)| match key {
            Key::Ours(kind) => Some(format!("{} {:.2} ms in {:.1}", kind.text(), ms(k.ticks), per(k.passes))),
            _ => None,
        })
        .collect();
    if !ours.is_empty() {
        text += &format!("; ours by kind (ms, segments): {}", ours.join(", "));
    }
    text
}

struct Lines {
    sums: Sums,
    since: std::time::Instant,
    frame: u64,
    ticks_per_ms: f64,
    /// The card's working milliseconds by its spans at the last line.
    working: Option<f64>,
}

static LINES: Mutex<Option<Lines>> = Mutex::new(None);

/// The card's working milliseconds by its spans so far, if they are on.
#[cfg(feature = "diagnostics")]
fn working_ms() -> Option<f64> {
    super::spans::working_ms()
}

/// (No spans in this build.)
#[cfg(not(feature = "diagnostics"))]
fn working_ms() -> Option<f64> {
    None
}

/// Adds a list's stamps, and writes the line when it is time.
fn add(marks: &[Mark], stamps: &[u64], dropped: u64, apart: bool) {
    let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
    let l = match lines.as_mut() {
        Some(l) => l,
        None => {
            let ticks_per_ms = super::host()
                // SAFETY: a live queue.
                .and_then(|h| unsafe { h.queue.GetTimestampFrequency() }.ok())
                .map_or(1e5, |f| f as f64 / 1000.0);
            lines.insert(Lines {
                sums: Sums::default(),
                since: std::time::Instant::now(),
                frame: crate::frame::current(),
                ticks_per_ms,
                working: working_ms(),
            })
        }
    };
    sum(&mut l.sums, marks, stamps, dropped, apart);
    if l.since.elapsed() < std::time::Duration::from_secs(5) {
        return;
    }
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(l.frame).max(1) as f64;
    let sums = std::mem::take(&mut l.sums);
    let working_now = working_ms();
    let working = match (working_now, l.working) {
        (Some(now), Some(then)) => Some((now - then) / frames),
        _ => None,
    };
    let text = line(&sums, frames, l.ticks_per_ms, working);
    l.since = std::time::Instant::now();
    l.frame = frame;
    l.working = working_now;
    drop(lines);
    tracing::info!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(format: u32, width: u64, height: u32) -> Target {
        Target { format, width, height }
    }

    #[test]
    fn keys_name_targets_programs_and_ours() {
        let one = Targets { colours: vec![target(10, 2560, 1440)], depth: Some(target(40, 2560, 1440)) };
        assert_eq!(one.text(), "1 target R16G16B16A16_FLOAT 2560x1440 + D32_FLOAT");
        let three = Targets {
            colours: vec![target(28, 2560, 1440), target(24, 2560, 1440), target(34, 1280, 720)],
            depth: Some(target(20, 2560, 1440)),
        };
        assert_eq!(
            three.text(),
            "3 targets R8G8B8A8_UNORM 2560x1440, R10G10B10A2_UNORM 2560x1440, R16G16_FLOAT 1280x720 + D32_FLOAT_S8X24_UINT"
        );
        let shadow = Targets { colours: Vec::new(), depth: Some(target(55, 2048, 2048)) };
        assert_eq!(shadow.text(), "no target + D16_UNORM 2048x2048");
        assert_eq!(Targets::default().text(), "no target");
        assert_eq!(Key::Clear(Arc::new(one)).text(), "1 target R16G16B16A16_FLOAT 2560x1440 + D32_FLOAT (clear only)");
        assert_eq!(Key::Ours(Ours::Fills).text(), "ours: fills on the card");
        assert_eq!(Key::Dispatch("CS_Refit".into()).text(), "CS_Refit");
        assert_eq!(format_name(91), "B8G8R8A8_UNORM_SRGB");
        assert_eq!(format_name(130), "format 130");
    }

    #[test]
    fn segments_follow_passes_and_steps_of_ours() {
        let mut r = Recording::default();
        let cap = 64;
        let a = || Targets { colours: vec![target(10, 2560, 1440)], depth: None };
        assert_eq!(r.begin(cap, Key::Start), Some(0));
        // Targets set: a pass; the same set again: nothing.
        assert_eq!(r.targets(cap, 1, a), Some(1));
        assert_eq!(r.targets(cap, 1, || unreachable!()), None);
        // Draws into it: no stamp.
        assert_eq!(r.draw(cap, Some("PS_A".into())), None);
        assert_eq!(r.draw(cap, Some("PS_A".into())), None);
        // A step of ours in the middle, and back to the same pass.
        let (at, restore) = r.ours(cap, Ours::Twins);
        assert_eq!(at, Some(2));
        // A step of the same kind inside it: nothing.
        assert!(r.ours(cap, Ours::Twins).1.is_none());
        assert_eq!(r.back(cap, restore.unwrap()), Some(3));
        assert_eq!(r.draw(cap, Some("PS_B".into())), None);
        // Dispatches of one program: one segment; another program: another.
        assert_eq!(r.dispatch(cap, "CS_X".into()), Some(4));
        assert_eq!(r.dispatch(cap, "CS_X".into()), None);
        assert_eq!(r.dispatch(cap, "CS_Y".into()), Some(5));
        // A step of ours, then a draw: the segment that went on after it is
        // the draw's pass (no stamp of its own).
        let (_, restore) = r.ours(cap, Ours::Clamps);
        assert_eq!(r.back(cap, restore.unwrap()), Some(7));
        assert_eq!(r.draw(cap, Some("PS_C".into())), None);
        // Targets set and nothing drawn: a pass, clear only.
        assert_eq!(r.targets(cap, 2, a), Some(8));
        assert_eq!(r.end(cap), Some(9));
        let keys: Vec<Option<&Key>> = r.marks.iter().map(|m| m.key.as_ref()).collect();
        let t = Key::Targets(Arc::new(a()));
        assert_eq!(
            keys,
            [
                Some(&Key::Start),
                Some(&t),
                Some(&Key::Ours(Ours::Twins)),
                Some(&t),
                Some(&Key::Dispatch("CS_X".into())),
                Some(&Key::Dispatch("CS_Y".into())),
                Some(&Key::Ours(Ours::Clamps)),
                Some(&t),
                Some(&t),
                None
            ]
        );
        // Mark 3 goes on with the pass begun at 1; mark 7 begins one (the
        // title's last pass was a dispatch's).
        let passes: Vec<u32> = r.marks.iter().map(|m| m.pass).collect();
        assert_eq!(passes, [0, 1, 2, 1, 4, 5, 6, 7, 8, 9]);
        assert_eq!(r.marks[1].draws + r.marks[3].draws, 3);
        assert_eq!(r.marks[4].dispatches, 2);
        // 10 ticks each segment; the last pass drew nothing.
        let stamps: Vec<u64> = (1..=10).map(|n| n * 10).collect();
        let mut s = Sums::default();
        sum(&mut s, &r.marks, &stamps, 0, false);
        let k = &s.keys[&t];
        assert_eq!((k.ticks, k.passes, k.draws), (30, 2, 4));
        assert_eq!(k.names[&Arc::<str>::from("PS_A")], 2);
        let clear = &s.keys[&Key::Clear(Arc::new(a()))];
        assert_eq!((clear.ticks, clear.passes), (10, 1));
        assert_eq!(s.keys[&Key::Ours(Ours::Twins)].ticks, 10);
        assert_eq!(s.keys[&Key::Dispatch("CS_X".into())].dispatches, 2);
    }

    #[test]
    fn a_full_list_goes_on_as_one_segment_and_counts_what_it_dropped() {
        let mut r = Recording::default();
        let cap = 6;
        r.begin(cap, Key::Start);
        r.dispatch(cap, "CS_A".into());
        r.dispatch(cap, "CS_B".into());
        assert_eq!(r.dispatch(cap, "CS_C".into()), Some(3));
        // Place 4 is room for one segment and the end: it is the last, and
        // takes the rest of the list.
        assert_eq!(r.dispatch(cap, "CS_D".into()), Some(4));
        assert_eq!(r.marks[4].key, Some(Key::Capped));
        assert_eq!(r.dispatch(cap, "CS_E".into()), None);
        assert_eq!(r.ours(cap, Ours::Clamps).0, None);
        // Its dispatches are counted in it.
        assert_eq!(r.marks[4].dispatches, 2);
        assert_eq!(r.end(cap), Some(5));
        assert_eq!(r.dropped, 2);
        // A recording begun with no room left: nothing, counted.
        assert_eq!(r.begin(cap, Key::Start), None);
        assert_eq!(r.end(cap), None);
        assert_eq!(r.dropped, 3);
        let stamps = [100, 110, 0, 140, 150, 200];
        let mut s = Sums::default();
        sum(&mut s, &r.marks, &stamps, r.dropped, false);
        // The one before a stamp not written, and the one starting there.
        assert_eq!(s.unwritten, 2);
        assert_eq!(s.keys[&Key::Capped].ticks, 50);
        assert_eq!(s.keys[&Key::Capped].dispatches, 2);
        assert_eq!(s.dropped, 3);
    }

    #[test]
    fn the_line_lists_the_costliest_and_the_totals() {
        let mut s = Sums::default();
        let gbuffer = Arc::new(Targets { colours: vec![target(10, 2560, 1440)], depth: Some(target(40, 2560, 1440)) });
        let mut k = KeySum { ticks: 1200, passes: 2, draws: 1624, ..KeySum::default() };
        k.names.insert("PS_Rock".into(), 1000);
        k.names.insert("PS_Grass".into(), 600);
        k.names.insert("PS_Sky".into(), 20);
        k.names.insert("PS_Tiny".into(), 4);
        s.keys.insert(Key::Targets(gbuffer), k);
        s.keys.insert(
            Key::Dispatch("CS_Lights".into()),
            KeySum { ticks: 400, passes: 2, dispatches: 6, ..KeySum::default() },
        );
        s.keys.insert(Key::Ours(Ours::Textures), KeySum { ticks: 200, passes: 4, ..KeySum::default() });
        s.keys.insert(Key::Start, KeySum { ticks: 20, ..KeySum::default() });
        s.apart = 100;
        s.lists = 40;
        // 100 ticks a millisecond, two frames.
        let text = line(&s, 2.0, 100.0, Some(12.0));
        assert!(
            text.starts_with("the card's time by pass per frame (VICTORY_PASS_STAMPS=1): stamped 9.10 ms in 4.0 passes; "),
            "{text}"
        );
        assert!(
            text.contains(
                "6.00 ms in 1.0 passes, 812 draws: 1 target R16G16B16A16_FLOAT 2560x1440 + D32_FLOAT, most: PS_Rock, PS_Grass, PS_Sky; \
                 2.00 ms in 1.0 passes, 3 dispatches: CS_Lights; 1.00 ms in 2.0 passes: ours: texture uploads; "
            ),
            "{text}"
        );
        assert!(
            text.contains("; of ours in all 1.00 ms, the title's draws 6.00 ms, the title's dispatches 2.00 ms; not stamped 3.40 ms; "),
            "{text}"
        );
        // Without the spans: nothing said of what was not stamped.
        assert!(!line(&s, 2.0, 100.0, None).contains("; not stamped"));
        assert!(text.len() < 3_000);
        assert!(
            text.contains(
                "; the rest: 0.00 ms in 0 kinds of draws, 0.00 ms in 0 programs dispatched, 0.00 ms in 0 kinds of ours; of ours in all "
            ),
            "{text}"
        );
    }

    /// Every step of ours is named at the end, however small, costliest first.
    #[test]
    fn the_line_names_every_kind_of_ours() {
        let mut s = Sums::default();
        let listed = super::listed();
        for i in 0..listed + 1 {
            s.keys.insert(
                Key::Dispatch(format!("CS_{i}").into()),
                KeySum { ticks: 10_000 - i as u64, passes: 1, dispatches: 1, ..KeySum::default() },
            );
        }
        s.keys.insert(Key::Ours(Ours::TlasBuilds), KeySum { ticks: 50, passes: 5, ..KeySum::default() });
        s.keys.insert(Key::Ours(Ours::Sanitise), KeySum { ticks: 120, passes: 6, ..KeySum::default() });
        s.keys.insert(Key::Ours(Ours::Present), KeySum { ticks: 10, passes: 1, ..KeySum::default() });
        // 100 ticks a millisecond, one frame.
        let text = line(&s, 1.0, 100.0, None);
        assert!(
            text.ends_with(
                "; ours by kind (ms, segments): BLAS input sanitising 1.20 ms in 6.0, TLAS builds 0.50 ms in 5.0, present copies 0.10 ms in 1.0"
            ),
            "{text}"
        );
        // None of ours: nothing said.
        s.keys.retain(|k, _| !matches!(k, Key::Ours(_)));
        assert!(!line(&s, 1.0, 100.0, None).contains("ours by kind"));
    }

    /// Past the keys listed, the rest is summed by kind.
    #[test]
    fn the_line_sums_the_rest_by_kind() {
        let mut s = Sums::default();
        let listed = super::listed();
        // The costliest first: the programs, then two steps of ours, then a
        // draw pass.
        for i in 0..listed + 3 {
            s.keys.insert(
                Key::Dispatch(format!("CS_{i}").into()),
                KeySum { ticks: 10_000 - i as u64, passes: 1, dispatches: 1, ..KeySum::default() },
            );
        }
        s.keys.insert(Key::Ours(Ours::Textures), KeySum { ticks: 300, passes: 1, ..KeySum::default() });
        s.keys.insert(Key::Ours(Ours::Fills), KeySum { ticks: 200, passes: 1, ..KeySum::default() });
        let gbuffer = Arc::new(Targets { colours: vec![target(10, 64, 64)], depth: None });
        s.keys.insert(Key::Targets(gbuffer), KeySum { ticks: 100, passes: 1, draws: 1, ..KeySum::default() });
        s.keys.insert(Key::Start, KeySum { ticks: 50, ..KeySum::default() });
        // 100 ticks a millisecond, one frame.
        let text = line(&s, 1.0, 100.0, None);
        let programs = (listed..listed + 3).map(|i| 10_000 - i as u64).sum::<u64>() as f64 / 100.0;
        assert!(
            text.contains(&format!(
                "; the rest: 1.00 ms in 1 kinds of draws, {programs:.2} ms in 3 programs dispatched, 5.00 ms in 2 kinds of ours; "
            )),
            "{text}"
        );
    }
}
