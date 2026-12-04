//! Compacted sizes of ray-tracing structures, answered at the builder's
//! call (`VICTORY_BVH_SIZE_ANSWER`).
//!
//! The title asks for a new structure's compacted size in an element of a
//! batched build (a postbuild-info desc of the compacted-size kind naming an
//! 8-byte slot of a small buffer). It reads the slot a frame or two later
//! without looking whether the answer came, takes memory of that size from
//! its pool and has the structure copied (compacted) there. The answer is
//! stored by one of the builder's programs on the card, and our submissions
//! land up to two frames late: the title read what the slot held before,
//! another structure's size, and the copy wrote over the structures beside
//! it (run light-11; `memory.rs`'s `sizes_wait`, which did not help, and
//! `docs/fork-ray-tracing.md`, "Known gaps").
//!
//! So the size goes into the slot on the title's thread: what the builder
//! itself says a structure of those inputs can take at most
//! (`ResultDataMaxSizeInBytes` of its prebuild info), remembered by the
//! inputs' shape from the title's own prebuild calls (wrapped too) or asked
//! of the builder again. It goes in during the call, before the real call
//! and again after (if the slot is still that call's: [`Hold::generation`]).
//! `VICTORY_BVH_SIZE_ANSWER_AT=submit` puts it in when the title submits the
//! list the build was recorded into instead ([`submitted`], from
//! `crate::queue`'s `ExecuteCommandLists`; a list not seen submitted at the
//! end of the frame after the call, [`frame_begun`]; a slot's answers in the
//! order of the calls, [`Slots::store`]), as the console's card writes it
//! when that list runs. That did not help (run ab13-slots-diag): the title
//! reads the slot on another thread in the frame after the build, before or
//! after the next build's answer goes in, whenever that is.
//!
//! The title reuses its slots every frame and may read either of two
//! consecutive builds' answers (runs ab12-calls, ab13-slots-diag: always the
//! build's own or the next one's, never an earlier one). So the value put in
//! is the largest of the build's own bound and the own bounds of the slot's
//! previous asks of the last two frames (`VICTORY_BVH_SIZE_ANSWER_OVER`,
//! [`Slots::over`]): whichever of the two the title reads, it is at least the
//! bound of the build it copies. The builder's
//! store into such a slot, which lands frames later, is kept out of title
//! memory (by both ways what shaders wrote lands: `crate::shadow`'s
//! `put_changed`, [`keep_answers`], and `crate::land`'s pieces,
//! [`keep_landing`]) until as many stores as answers put there have
//! been kept out, the title writes the slot itself, or [`hold_frames`]
//! frames have gone by; a slot asked for another kind of information is the
//! builder's again.
//!
//! The cost is room in the title's own pool: each compacted structure takes
//! its uncompacted bound there. The copy still writes only the compacted
//! bytes. The log line says how much more that is than the compacted sizes
//! the builder stored ([`answer`]).
//!
//! With `VICTORY_BVH_CALLS=<file>` the two wrappers are bound even when
//! sizes are not answered, and write each prebuild call, each build of a
//! batch (with the bound and the answer) and the ends of holds into that
//! file (`crate::bvh_calls`).
//!
//! The approach is jaxe's open PR #131 (github.com/eikkapine/jaxe, by
//! frutiger-aero-yams, `JAXE_BVH_SIZE_ANSWER`, which credits MTrv0's
//! GPL-3.0 AMD-UM fork); written anew here, bound through this fork's
//! import resolvers (`victory-hle`'s `bvh_probe::BuilderSizes`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::bvh_calls::Hex;

/// Whether the builder's calls are written to a file (`VICTORY_BVH_CALLS`,
/// `crate::bvh_calls`): the two wrappers are bound for that too, and then
/// answer sizes only if [`on`].
fn calls_on() -> bool {
    crate::bvh_calls::on()
}

/// A hold on `slot` ended otherwise than by its stores (`VICTORY_BVH_CALLS`).
fn hold_end(slot: u64, why: &str) {
    if calls_on() {
        crate::bvh_calls::say("hold_end", format_args!("slot={} why={why}", Hex(slot)));
    }
}

/// The builder's batched-build export.
pub const BATCHED_EXPORT: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
/// The builder's prebuild-info export.
pub const PREBUILD_EXPORT: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";

/// `VICTORY_BVH_SIZE_ANSWER` with `VICTORY_BVH_BUILDER`: on only while the
/// builder may run (`1`), unless `0`. With ray tracing off the builder's
/// programs do not run and nothing is answered or kept.
fn parse_on(builder: Option<&str>, answer: Option<&str>) -> bool {
    builder.is_some_and(|v| v.trim() == "1") && answer.is_none_or(|v| v.trim() != "0")
}

/// Whether compacted sizes are answered at the builder's call
/// (`VICTORY_BVH_SIZE_ANSWER`; on with `VICTORY_BVH_BUILDER=1` unless `0`).
/// On by default there because the size put in is the builder's own bound
/// for those inputs, never less than what the copy writes, where without
/// it the title takes whatever the slot held before.
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        parse_on(var("VICTORY_BVH_BUILDER").as_deref(), var("VICTORY_BVH_SIZE_ANSWER").as_deref())
    })
}

/// When an answer goes into its slot (`VICTORY_BVH_SIZE_ANSWER_AT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnswerAt {
    /// During the builder's call, as the title records the build.
    Call,
    /// When the title submits the list the build was recorded into: on the
    /// console the card writes the slot when that list runs, so until then
    /// the slot holds the answer of the build before. The title reads it in
    /// the frame after the build, at times after it has recorded the next
    /// build into the same slot (run ab12-calls).
    Submit,
}

/// `submit`: [`AnswerAt::Submit`]; anything else (unset): [`AnswerAt::Call`],
/// the earliest store, so that a read never finds an answer older than the
/// build's own.
fn parse_at(v: Option<&str>) -> AnswerAt {
    if v.is_some_and(|v| v.trim().eq_ignore_ascii_case("submit")) { AnswerAt::Submit } else { AnswerAt::Call }
}

/// How many of a slot's previous asks an answer is raised over
/// (`VICTORY_BVH_SIZE_ANSWER_OVER=<n>`, 1; `0`: none, each answer is its
/// build's own bound, as before; at most [`OVER_MOST`]). See [`Slots::over`].
fn answer_over() -> usize {
    static OVER: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *OVER.get_or_init(|| parse_over(std::env::var("VICTORY_BVH_SIZE_ANSWER_OVER").ok().as_deref()))
}

/// The most previous asks looked at.
const OVER_MOST: usize = 8;
/// An earlier ask of the slot counts if it was at most so many frames before.
const OVER_FRAMES: u64 = 2;

/// `VICTORY_BVH_SIZE_ANSWER_OVER`: a number (at most [`OVER_MOST`]); unset
/// or not a number: 1.
fn parse_over(v: Option<&str>) -> usize {
    v.and_then(|v| v.trim().parse::<usize>().ok()).map_or(1, |n| n.min(OVER_MOST))
}

/// `VICTORY_BVH_SIZE_ANSWER_AT=call|submit` (default `call`). Says once
/// which, and [`answer_over`], when sizes are answered.
fn answer_at() -> AnswerAt {
    static AT: std::sync::OnceLock<AnswerAt> = std::sync::OnceLock::new();
    *AT.get_or_init(|| {
        let at = parse_at(std::env::var("VICTORY_BVH_SIZE_ANSWER_AT").ok().as_deref());
        if on() {
            let (mode, how) = match at {
                AnswerAt::Call => ("call", "during the builder's call, as the title records the build"),
                AnswerAt::Submit => (
                    "submit",
                    "when the title submits the list the build was recorded into (at the latest at the end of the frame after the call)",
                ),
            };
            tracing::info!(mode, "structure builder: compacted sizes go into their slots {how} (VICTORY_BVH_SIZE_ANSWER_AT=call|submit)");
            let over = answer_over();
            tracing::info!(
                over,
                "structure builder: a compacted size put into a slot is the largest of its build's own bound and the own bounds of the \
                 slot's previous {over} asks made at most {OVER_FRAMES} frames before (VICTORY_BVH_SIZE_ANSWER_OVER=<n>, 0: the own \
                 bound alone)"
            );
        }
        at
    })
}

// The descriptions, as d3d12.h and the console's header lay them out.
/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`: the destination,
/// at 8 the inputs, at 32 the source, at 40 the scratch memory.
#[cfg(test)]
const BUILD_DESC_BYTES: usize = 48;
const INPUTS_BYTES: usize = 24;
const GEOMETRY_DESC_BYTES: usize = 56;
/// `D3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2`: the
/// build desc, at 48 the number of postbuild-info descs, at 56 their address.
const ELEMENT_BYTES: usize = 80;
/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC`: the
/// destination, at 8 the kind.
const POSTBUILD_DESC_BYTES: usize = 16;
/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE`.
const COMPACTED_SIZE: u32 = 0;
/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE`.
const PERFORM_UPDATE: u32 = 0x20;
/// Most elements of a batch and geometries of a level looked at.
const MOST: usize = 4096;

fn dword(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn qword(b: &[u8], at: usize) -> u64 {
    u64::from(dword(b, at)) | u64::from(dword(b, at + 4)) << 32
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS`: what a size
/// follows from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Inputs {
    top: bool,
    flags: u32,
    count: u32,
    /// The descs are an array of pointers to them (layout 1).
    pointers: bool,
    descs: u64,
}

impl Inputs {
    fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < INPUTS_BYTES {
            return None;
        }
        let (kind, layout) = (dword(b, 0), dword(b, 12));
        (kind <= 1 && layout <= 1).then(|| Self {
            top: kind == 0,
            flags: dword(b, 4),
            count: dword(b, 8),
            pointers: layout == 1,
            descs: qword(b, 16),
        })
    }

    /// The shape of the inputs: kind, flags, count and each geometry's kind,
    /// flags, formats and counts. No address: the builder tells sizes before
    /// anything is placed.
    fn key(&self, geometries: &[Geometry]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.top, self.flags, self.count, geometries).hash(&mut h);
        h.finish()
    }
}

/// `D3D12_RAYTRACING_GEOMETRY_DESC`: what of it a size follows from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Geometry {
    Triangles { flags: u32, index_format: u32, vertex_format: u32, indices: u32, vertices: u32 },
    Boxes { flags: u32, count: u64 },
}

impl Geometry {
    fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < GEOMETRY_DESC_BYTES {
            return None;
        }
        let flags = dword(b, 4);
        match dword(b, 0) {
            0 => Some(Self::Triangles {
                flags,
                index_format: dword(b, 16),
                vertex_format: dword(b, 20),
                indices: dword(b, 24),
                vertices: dword(b, 28),
            }),
            1 => Some(Self::Boxes { flags, count: qword(b, 8) }),
            _ => None,
        }
    }
}

/// Reads `len` bytes of title memory at an address, if they are there.
type Read<'a> = &'a dyn Fn(u64, usize) -> Option<Vec<u8>>;

/// The geometry descs of bottom-level `inputs`, all or none (none for a top
/// level: its size follows from the count of instances).
fn geometries(read: Read, inputs: &Inputs) -> Option<Vec<Geometry>> {
    if inputs.top {
        return Some(Vec::new());
    }
    let n = inputs.count as usize;
    if n == 0 || n > MOST {
        return None;
    }
    if inputs.pointers {
        let pointers = read(inputs.descs, 8 * n)?;
        (0..n).map(|k| Geometry::parse(&read(qword(&pointers, 8 * k), GEOMETRY_DESC_BYTES)?)).collect()
    } else {
        read(inputs.descs, GEOMETRY_DESC_BYTES * n)?
            .chunks_exact(GEOMETRY_DESC_BYTES)
            .map(Geometry::parse)
            .collect()
    }
}

/// Whether an element's build desc looks like a build the title asked for,
/// not bytes read from the wrong place.
fn plausible(b: &[u8], inputs: &Inputs) -> bool {
    let (dest, source) = (qword(b, 0), qword(b, 32));
    let address = |a: u64| a != 0 && a < 1 << 40 && a.is_multiple_of(256);
    address(dest)
        && inputs.flags < 0x100
        && inputs.count < 1 << 24
        && (inputs.count == 0 || inputs.descs != 0)
        && (source == 0 || address(source))
        && (inputs.flags & PERFORM_UPDATE == 0 || source != 0)
}

/// What a batched build of `count` elements at `descs` asks: the
/// compacted-size slots with the size to put there, and the slots asked
/// for another kind of information (or whose size is not known).
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    answers: Vec<(u64, u64)>,
    others: Vec<u64>,
    /// Compacted sizes asked whose bound was not known.
    unknown: u64,
}

/// [`Plan`] of a batch; `size` gives the most bytes a structure of the
/// element's inputs can take, from their shape's key (if its geometry could
/// be read) and the inputs' address.
fn plan(read: Read, count: u32, descs: u64, size: &mut dyn FnMut(Option<u64>, u64) -> Option<u64>) -> Plan {
    let mut p = Plan::default();
    let Some(all) = read(descs, ELEMENT_BYTES * (count as usize).min(MOST)) else {
        return p;
    };
    for (k, e) in all.chunks_exact(ELEMENT_BYTES).enumerate() {
        let (posts, posts_at) = (dword(e, 48), qword(e, 56));
        let Some(inputs) = Inputs::parse(&e[8..]).filter(|i| plausible(e, i) && (1..=8).contains(&posts)) else {
            continue;
        };
        let Some(posts) = read(posts_at, POSTBUILD_DESC_BYTES * posts as usize) else {
            continue;
        };
        let mut bound = None;
        for post in posts.chunks_exact(POSTBUILD_DESC_BYTES) {
            let (slot, kind) = (qword(post, 0), dword(post, 8));
            if kind != COMPACTED_SIZE || slot == 0 || !slot.is_multiple_of(8) {
                p.others.push(slot);
                continue;
            }
            let at = descs + (k * ELEMENT_BYTES + 8) as u64;
            let got = *bound.get_or_insert_with(|| size(geometries(read, &inputs).map(|g| inputs.key(&g)), at));
            match got.filter(|&s| s != 0 && s < 1 << 32) {
                Some(s) => p.answers.push((slot, s)),
                None => {
                    p.unknown += 1;
                    p.others.push(slot);
                }
            }
        }
    }
    p
}

/// The most bytes the builder told the title, by builder and input shape
/// ([`told_key`]); at most [`TOLD_MOST`] of them, the oldest let go first.
#[derive(Default)]
struct Told {
    sizes: HashMap<u64, u64>,
    order: VecDeque<u64>,
}

const TOLD_MOST: usize = 4096;

impl Told {
    /// The largest size told for a key stays: the batched build names no
    /// stream desc we can read, so an answer cannot pick the prebuild call
    /// of the same stream desc; the largest is never below the bound of the
    /// call the title sized that build's destination by (whichever stream
    /// desc it passed), and a build does not outgrow its destination nor a
    /// compaction its build.
    fn put(&mut self, key: u64, size: u64) {
        if let Some(was) = self.sizes.get_mut(&key) {
            *was = (*was).max(size);
            return;
        }
        self.sizes.insert(key, size);
        self.order.push_back(key);
        if self.order.len() > TOLD_MOST
            && let Some(oldest) = self.order.pop_front()
        {
            self.sizes.remove(&oldest);
        }
    }
}

/// What a told size is remembered by: the builder object (`this`; another
/// one could size otherwise) and the inputs' shape ([`Inputs::key`]).
fn told_key(this: usize, shape: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (this, shape).hash(&mut h);
    h.finish()
}

/// A slot that holds an answer of ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hold {
    /// The size put there.
    size: u64,
    /// Which answer: every one put has its own number, so that a batched
    /// call puts its answer again after the real call only while the slot
    /// is still its own, not over a later call's answer.
    generation: u64,
    /// The frame of the last answer: the hold ends [`hold_frames`] after it.
    frame: u64,
    /// The builder's stores still to come, one for each answer put since
    /// the hold began: the hold ends when the last has been kept out. Two
    /// stores that come back as one keep it to the frame bound.
    pending: u32,
}

/// Slots that hold an answer of ours, and answers waiting to go in.
#[derive(Default)]
struct Slots {
    held: BTreeMap<u64, Hold>,
    /// The last [`Hold::generation`] given.
    generation: u64,
    /// Answers given at the builder's call that are not in title memory yet
    /// ([`AnswerAt::Submit`]), in the order of the calls.
    queued: Vec<Queued>,
    /// By slot, its last asks ([`Slots::over`]): the build's own bound and
    /// the frame of the call, the oldest first.
    asked: BTreeMap<u64, Vec<(u64, u64)>>,
}

/// An answer that goes into its slot when the title submits the list its
/// build was recorded into ([`Slots::store`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Queued {
    slot: u64,
    size: u64,
    /// Given at the call: [`Hold::generation`] once it is in.
    generation: u64,
    /// The title's list the build was recorded into (the builder's `list`
    /// argument, as `ExecuteCommandLists` names it; 0: none).
    list: usize,
    /// The frame of the call.
    frame: u64,
}

/// Why an answer went into its slot then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// The title submitted its list.
    Submit,
    /// The fallback at a frame's end ([`due_at_frame`]).
    FrameEnd,
}

impl Why {
    fn name(self) -> &'static str {
        match self {
            Why::Submit => "submit",
            Why::FrameEnd => "frame_end",
        }
    }
}

/// What [`Slots::store`] did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Stored {
    /// Answers put into title memory because their list was submitted (or,
    /// earlier answers into the same slot, ahead of such an answer).
    submit: u64,
    /// Answers put at the frame-end fallback.
    frame_end: u64,
    /// Answers not put: the slot's memory was gone, or too many slots held.
    dropped: u64,
}

/// The most answers waiting: past it an answer goes in at the call. The
/// queue empties at every frame's end at the latest, and the title asks
/// some 500 sizes in its busiest frames.
const QUEUED_MOST: usize = 1 << 16;

/// Whether a queued answer is due at the beginning of frame `now` (the
/// frame counter has just reached it): one whose build was recorded into
/// no list we can tie to a submission once the frame of its call has ended;
/// any once the frame after that has ended, its list submitted or not (a
/// list closed or reset without being submitted keeps its answers until
/// then: the answer is the builder's bound, never less than what a copy of
/// that build writes, while the slot may hold a smaller older size).
fn due_at_frame(q: &Queued, now: u64) -> bool {
    now > q.frame && (q.list == 0 || now >= q.frame + 2)
}

/// The most frames a hold lasts if neither of the events that end it
/// comes (`VICTORY_BVH_SIZE_HOLD=<frames>`, 120): the builder's store lands
/// two or three frames after the call, later when its submission stalls.
/// Only a bound: a hold ends when its stores have been kept out or the title
/// writes the slot ([`Slots::keep`]).
fn hold_frames() -> u64 {
    static FRAMES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FRAMES.get_or_init(|| parse_frames(std::env::var("VICTORY_BVH_SIZE_HOLD").ok().as_deref()))
}

fn parse_frames(v: Option<&str>) -> u64 {
    v.and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(120)
}

/// The title uses a ring of slots in a small buffer.
const SLOTS_MOST: usize = 1 << 16;

/// What [`Slots::keep`] did to a piece.
#[derive(Debug, Default, PartialEq, Eq)]
struct Kept {
    /// The piece with each held slot as title memory has it (our answer);
    /// `None`: as it is.
    bytes: Option<Vec<u8>>,
    /// The builder's stores kept out.
    stores: u64,
    /// For those: the sizes we had answered, and what the builder stored.
    answered: u64,
    stored: u64,
    /// Holds ended because title memory no longer held our answer, and
    /// because they were too old. Something else than our answer there is
    /// the title's write (or one of the copies it asked for), or a store of
    /// the builder's that came by a way that passes neither [`keep_answers`]
    /// nor [`keep_landing`]: many of these and few stores kept out in a
    /// run's log say that the second is so.
    overwritten: u64,
    expired: u64,
}

impl Kept {
    /// `other`'s counts added (its bytes not).
    fn add(&mut self, other: &Kept) {
        self.stores += other.stores;
        self.answered += other.answered;
        self.stored += other.stored;
        self.overwritten += other.overwritten;
        self.expired += other.expired;
    }
}

/// What [`Slots::keep_landed`] did to a piece `crate::land` merges.
#[derive(Debug, Default, PartialEq, Eq)]
struct Landed {
    kept: Kept,
    /// The parts left to merge.
    parts: Vec<(usize, usize)>,
    /// Offsets of the CPU side's bytes, and the card's bytes they take.
    held: Vec<(usize, Vec<u8>)>,
}

/// `parts` without `[a, b)`.
fn cut(parts: &[(usize, usize)], a: usize, b: usize) -> Vec<(usize, usize)> {
    parts.iter().flat_map(|&(x, y)| [(x, y.min(a)), (x.max(b), y)]).filter(|(x, y)| x < y).collect()
}

impl Slots {
    /// Holds `slot` with the answer `size` put in `frame`: its generation,
    /// or `None` when too many slots are held.
    fn hold(&mut self, slot: u64, size: u64, frame: u64, most: u64) -> Option<u64> {
        let generation = self.generation + 1;
        self.put_hold(slot, size, generation, frame, most).then(|| {
            self.generation = generation;
            generation
        })
    }

    /// Holds `slot` with the answer `size` of `generation`, put in `frame`;
    /// false when too many slots are held. One more of the builder's stores
    /// is to come: its build's list runs after the answer is put.
    fn put_hold(&mut self, slot: u64, size: u64, generation: u64, frame: u64, most: u64) -> bool {
        let live = |h: &Hold| frame.saturating_sub(h.frame) <= most;
        if self.held.len() >= SLOTS_MOST {
            self.held.retain(|_, h| live(h));
        }
        if self.held.len() >= SLOTS_MOST && !self.held.contains_key(&slot) {
            return false;
        }
        let pending = self.held.get(&slot).filter(|h| live(h)).map_or(1, |h| h.pending.saturating_add(1));
        self.held.insert(slot, Hold { size, generation, frame, pending });
        true
    }

    /// Queues the answer `size` for `slot`, given at a call in `frame` that
    /// recorded its build into `list`: its generation, or `None` when the
    /// queue is full. Nothing is held yet: title memory still has what the
    /// slot held (an earlier answer, held as before, or the builder's).
    fn queue(&mut self, slot: u64, size: u64, list: usize, frame: u64) -> Option<u64> {
        if self.queued.len() >= QUEUED_MOST {
            return None;
        }
        self.generation += 1;
        self.queued.push(Queued { slot, size, generation: self.generation, list, frame });
        Some(self.generation)
    }

    /// Puts the queued answers `due` picks into their slots, and with each
    /// the earlier answers queued for the same slot (so that a slot's
    /// answers go in in the order of the calls, whatever order their lists
    /// are submitted in), each as [`Slots::hold`] holds an answer given at
    /// the call. `mapped` says whether a slot's memory is there, `write`
    /// puts an answer into it. Called with the slots' lock held across the
    /// writes: a copy-back that keeps answers ([`Slots::keep`]) sees the
    /// hold and title memory change together, so our own store never looks
    /// like another write to it.
    fn store(
        &mut self,
        due: &dyn Fn(&Queued) -> bool,
        why: Why,
        frame: u64,
        most: u64,
        mapped: &dyn Fn(u64) -> bool,
        write: &mut dyn FnMut(&Queued, Why),
    ) -> Stored {
        let mut out = Stored::default();
        // The last due answer of each slot: earlier ones of that slot go in
        // before it, due or not.
        let mut last: HashMap<u64, usize> = HashMap::new();
        for (k, q) in self.queued.iter().enumerate() {
            if due(q) {
                last.insert(q.slot, k);
            }
        }
        if last.is_empty() {
            return out;
        }
        let queued = std::mem::take(&mut self.queued);
        for (k, q) in queued.into_iter().enumerate() {
            if !last.get(&q.slot).is_some_and(|&l| k <= l) {
                self.queued.push(q);
                continue;
            }
            if !mapped(q.slot) {
                out.dropped += 1;
                if self.held.remove(&q.slot).is_some() {
                    hold_end(q.slot, "unmapped");
                }
                continue;
            }
            if !self.put_hold(q.slot, q.size, q.generation, frame, most) {
                out.dropped += 1;
                continue;
            }
            write(&q, why);
            match why {
                Why::Submit => out.submit += 1,
                Why::FrameEnd => out.frame_end += 1,
            }
        }
        out
    }

    /// The size to put into `slot` for a build asked for in `frame` whose own
    /// bound is `own`: the largest of `own` and the own bounds (not the
    /// values put in, so that nothing ratchets up) of the slot's previous
    /// `over` asks, each only if made at most [`OVER_FRAMES`] frames before.
    /// The ask is remembered. `over` 0: `own`.
    ///
    /// The title reads a slot in the frame after a build, on another thread,
    /// sometimes after the next build into it has been answered: it gets one
    /// of two consecutive answers, so each is at least the bound of the build
    /// before it as well.
    fn over(&mut self, slot: u64, own: u64, frame: u64, over: usize) -> u64 {
        if over == 0 {
            return own;
        }
        let recent = |f: u64| f <= frame && frame - f <= OVER_FRAMES;
        if self.asked.len() >= SLOTS_MOST && !self.asked.contains_key(&slot) {
            self.asked.retain(|_, past| past.last().is_some_and(|&(_, f)| recent(f)));
            if self.asked.len() >= SLOTS_MOST {
                return own;
            }
        }
        let past = self.asked.entry(slot).or_default();
        let raised = past.iter().rev().take(over).filter(|&&(_, f)| recent(f)).fold(own, |m, &(b, _)| m.max(b));
        past.push((own, frame));
        if past.len() > over {
            past.drain(..past.len() - over);
        }
        raised
    }

    /// Whether `slot` still holds the answer of `generation`.
    fn current(&self, slot: u64, generation: u64) -> bool {
        self.held.get(&slot).is_some_and(|h| h.generation == generation)
    }

    /// `merged` (what would go into title memory at `at`, `title` what was
    /// read there before) with each held slot's bytes as title memory holds
    /// them `now`: our answer. So neither the builder's late store (where
    /// `merged` differs from `title`) nor bytes read before the answer was
    /// put (where `title` is older than the answer) go over it. A slot where
    /// title memory holds something else was written by another (the title,
    /// reusing it: [`Kept::overwritten`]): it is the title's again, and so
    /// is one held too long. Called with the lock
    /// held across the write that follows ([`keep_answers`]).
    fn keep(&mut self, at: u64, title: &[u8], merged: &[u8], now: Read, frame: u64, most: u64) -> Kept {
        let to = at + merged.len().min(title.len()) as u64;
        let mut k = Kept::default();
        let mut ended = Vec::new();
        for (&slot, hold) in self.held.range_mut(at.saturating_sub(7)..to) {
            if frame.saturating_sub(hold.frame) > most {
                k.expired += 1;
                ended.push(slot);
                hold_end(slot, "age");
                continue;
            }
            let answer = hold.size.to_le_bytes();
            if now(slot, 8).is_none_or(|b| b != answer) {
                k.overwritten += 1;
                ended.push(slot);
                hold_end(slot, "other_write");
                continue;
            }
            // The piece's [a, b) is the slot's [s, s + b - a).
            let (a, b) = ((slot.max(at) - at) as usize, ((slot + 8).min(to) - at) as usize);
            let s = (at + a as u64 - slot) as usize;
            let ours = &answer[s..s + b - a];
            if merged[a..b] != *ours {
                k.bytes.get_or_insert_with(|| merged.to_vec())[a..b].copy_from_slice(ours);
            }
            if merged[a..b] != title[a..b] {
                let mut stored = answer;
                stored[s..s + b - a].copy_from_slice(&merged[a..b]);
                k.stores += 1;
                k.answered += hold.size;
                k.stored += u64::from_le_bytes(stored);
                if calls_on() {
                    let part = if b - a < 8 { " partial=1" } else { "" };
                    crate::bvh_calls::say(
                        "compacted",
                        format_args!("slot={} value={} answered={}{part}", Hex(slot), u64::from_le_bytes(stored), hold.size),
                    );
                }
                hold.pending = hold.pending.saturating_sub(1);
                if hold.pending == 0 {
                    ended.push(slot);
                }
            }
        }
        for slot in ended {
            self.held.remove(&slot);
        }
        k
    }

    /// [`Slots::keep`] for a piece `crate::land` merges: `parts` (offsets
    /// from `at`, in order) of the card's bytes go into title memory where
    /// they differ from the CPU side's, title memory read just before
    /// (`crate::safecopy::merge`), not as a whole stretch read earlier.
    /// `sides` gives the card's bytes and the CPU side's at offsets
    /// `[a, b)`. Each held slot in the parts is kept as `put_changed` keeps
    /// it: over what title memory holds there `now`, with the card's bytes
    /// put in where they differ from the CPU side's. If its hold stands
    /// after that (a store kept out, or none come yet), the slot is cut out
    /// of the parts and the CPU side takes the card's bytes there, as the
    /// merge would have: the merge neither writes our answer over nor finds
    /// the store again (nor a later one the card writes meanwhile, which is
    /// the next landing's). A slot whose hold ends here (another write, or
    /// age) stays in, and the merge puts the card's bytes as before.
    fn keep_landed(
        &mut self,
        at: u64,
        parts: &[(usize, usize)],
        sides: &mut dyn FnMut(usize, usize) -> (Vec<u8>, Vec<u8>),
        now: Read,
        frame: u64,
        most: u64,
    ) -> Landed {
        let mut out = Landed { parts: parts.to_vec(), ..Landed::default() };
        let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
            return out;
        };
        let (from, to) = (at + first.0 as u64, at + last.1 as u64);
        let slots: Vec<u64> = self.held.range(from.saturating_sub(7)..to).map(|(&slot, _)| slot).collect();
        for slot in slots {
            // The slot's bytes in the parts, as offsets of the piece.
            let (lo, hi) = (slot.max(at) - at, slot + 8 - at);
            let windows: Vec<(usize, usize)> =
                parts.iter().map(|&(a, b)| ((a as u64).max(lo) as usize, (b as u64).min(hi) as usize)).filter(|(a, b)| a < b).collect();
            let (Some(&(a, _)), Some(&(_, b))) = (windows.first(), windows.last()) else {
                continue;
            };
            let Some(was) = now(at + a as u64, b - a) else {
                continue;
            };
            let (card, held) = sides(a, b);
            // Between two parts the title's bytes stay: as the CPU side's.
            let inside = |i: usize| windows.iter().any(|&(x, y)| (x..y).contains(&(a + i)));
            let merged: Vec<u8> = (0..b - a).map(|i| if inside(i) && card[i] != held[i] { card[i] } else { was[i] }).collect();
            let k = self.keep(at + a as u64, &was, &merged, now, frame, most);
            out.kept.add(&k);
            if k.overwritten + k.expired != 0 {
                continue;
            }
            for &(x, y) in &windows {
                out.parts = cut(&out.parts, x, y);
                if card[x - a..y - a] != held[x - a..y - a] {
                    out.held.push((x, card[x - a..y - a].to_vec()));
                }
            }
        }
        out
    }
}

static SLOTS: Mutex<Slots> = Mutex::new(Slots { held: BTreeMap::new(), generation: 0, queued: Vec::new(), asked: BTreeMap::new() });
/// How many answers are queued ([`Slots::queued`]), set under the slots'
/// lock: a submission or a frame's beginning with none queued looks no
/// further than this load.
static QUEUED: AtomicUsize = AtomicUsize::new(0);
/// The span answered slots ever lay in: a piece outside it is not looked at.
static SPAN: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(0)];
static TOLD: std::sync::LazyLock<Mutex<Told>> = std::sync::LazyLock::new(Mutex::default);
/// The title's prebuild calls without and with a stream desc: the builder
/// is asked again in the title's form only when it was only seen without.
static STREAMS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Since the start, by the indices below: slots answered, compacted sizes
/// whose bound was not known, the builder's stores kept out, bytes
/// answered, of the stores kept out the bytes answered and those stored,
/// holds ended by another write there ([`Kept::overwritten`]) and by age;
/// answers put into their slots at the call, at the title's submission of
/// their list and at the frame-end fallback, and answers dropped
/// ([`Stored`]); answers raised over an earlier ask's bound ([`Slots::over`])
/// and the bytes put in over the builds' own bounds.
static COUNTS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
const ANSWERED: usize = 0;
const UNKNOWN: usize = 1;
const KEPT: usize = 2;
const ANSWERED_BYTES: usize = 3;
const KEPT_ANSWERED_BYTES: usize = 4;
const KEPT_STORED_BYTES: usize = 5;
const OVERWRITTEN: usize = 6;
const EXPIRED: usize = 7;
const STORED_CALL: usize = 8;
const STORED_SUBMIT: usize = 9;
const STORED_FRAME_END: usize = 10;
const DROPPED: usize = 11;
const RAISED: usize = 12;
const RAISED_BYTES: usize = 13;

/// `len` bytes of committed title memory at `at`.
fn title_bytes(at: u64, len: usize) -> Option<Vec<u8>> {
    if at == 0 || len == 0 || at >= 1 << 47 || !crate::texture::committed(at as *const u8, len) {
        return None;
    }
    // SAFETY: committed memory, read on the title's thread while it waits
    // in one of the wrappers below for memory it passed.
    Some(unsafe { std::slice::from_raw_parts(at as *const u8, len) }.to_vec())
}

/// What [`keep_answers`] and [`keep_landing`] give: the bytes to write or
/// the parts to merge, and the slots' lock, held until this is dropped
/// after the write.
pub(crate) struct Keeping {
    bytes: Option<Vec<u8>>,
    parts: Option<Vec<(usize, usize)>>,
    _slots: Option<std::sync::MutexGuard<'static, Slots>>,
}

impl Keeping {
    const NONE: Keeping = Keeping { bytes: None, parts: None, _slots: None };

    /// What to write in place of `merged`, if not `merged` itself.
    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    /// The parts of a landed piece to merge, if not those given.
    pub(crate) fn parts(&self) -> Option<&[(usize, usize)]> {
        self.parts.as_deref()
    }
}

/// Whether title memory `[from, to)` meets the span answered slots ever lay
/// in: two atomic loads.
fn near(from: u64, to: u64) -> bool {
    from < SPAN[1].load(Ordering::Relaxed) && to > SPAN[0].load(Ordering::Relaxed)
}

/// Title memory read as the copy-back reads (a page taken away meanwhile
/// fails it): not by the title's thread waiting in a call of its own.
fn now(at: u64, len: usize) -> Option<Vec<u8>> {
    let mut b = vec![0; len];
    crate::host::read_into(at as *const u8, &mut b).then_some(b)
}

/// What [`Slots::keep`] did, into the counts of the log line.
fn count(k: &Kept) {
    let counted =
        [(KEPT, k.stores), (KEPT_ANSWERED_BYTES, k.answered), (KEPT_STORED_BYTES, k.stored), (OVERWRITTEN, k.overwritten), (EXPIRED, k.expired)];
    for (i, n) in counted {
        if n != 0 {
            COUNTS[i].fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// Before what shaders wrote goes into title memory at `at` (`title` what
/// was read there, `merged` what would be put): the slots holding an answer
/// of ours keep it ([`Slots::keep`]). For a piece in the span of answered
/// slots the slots' lock is held until what this returns is dropped, after
/// the write: an answer put meanwhile (on the title's thread, [`answer`])
/// waits, and is not written over by bytes from before it. Outside that
/// span, the common case: two atomic loads and nothing else.
///
/// Lock order: a copy's own locks (`crate::shadow`'s snapshot, merging),
/// then this lock, then the watch's (the write's faults, `landing`) and the
/// mapping's, as in [`answer`]; nothing that holds a watch lock or the
/// mapping calls in here, nor does the title's thread hold a copy's lock
/// when it answers. The write's waits for a change of mapping are bounded
/// (a second).
pub(crate) fn keep_answers(at: usize, title: &[u8], merged: &[u8]) -> Keeping {
    let (from, to) = (at as u64, (at + merged.len().min(title.len())) as u64);
    if !near(from, to) {
        return Keeping::NONE;
    }
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let k = slots.keep(from, title, merged, &now, crate::frame::current(), hold_frames());
    count(&k);
    Keeping { bytes: k.bytes, parts: None, _slots: Some(slots) }
}

/// [`keep_answers`] for a piece `crate::land` merges into title memory
/// from `title` on (`crate::land::piece`: the card's bytes at `now`, the
/// CPU side's at `held`, `parts` the offsets that land): the slots holding
/// an answer of ours are cut out of the parts ([`Slots::keep_landed`]),
/// and [`Keeping::parts`] says what is left. The same lock, held the same
/// way: across the merge, only for a piece in the span of answered slots;
/// outside it two atomic loads. Taken before the merge takes the mapping
/// (`crate::watch::title_memory_reading_now`) or opens a guard.
///
/// # Safety
/// `crate::land::piece`'s: `now` and `held` are ours from 0 to the last
/// part's end, and nothing but the card writes `now`, nothing but this
/// call's caller `held`.
pub(crate) unsafe fn keep_landing(title: usize, now: *const u8, held: *mut u8, parts: &[(usize, usize)]) -> Keeping {
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
        return Keeping::NONE;
    };
    if !near((title + first.0) as u64, (title + last.1) as u64) {
        return Keeping::NONE;
    }
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let mut sides = |a: usize, b: usize| {
        let (mut card, mut was) = (vec![0; b - a], vec![0; b - a]);
        // SAFETY: inside the parts (the caller's); the card may be writing
        // `now`, and each byte read is one it held at some moment.
        unsafe {
            std::ptr::copy_nonoverlapping(now.add(a), card.as_mut_ptr(), b - a);
            std::ptr::copy_nonoverlapping(held.add(a), was.as_mut_ptr(), b - a);
        }
        (card, was)
    };
    let l = slots.keep_landed(title as u64, parts, &mut sides, &self::now, crate::frame::current(), hold_frames());
    for (at, bytes) in &l.held {
        // SAFETY: inside the parts; the caller's alone.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), held.add(*at), bytes.len()) };
    }
    count(&l.kept);
    Keeping { bytes: None, parts: Some(l.parts), _slots: Some(slots) }
}

/// Whether `slot` holds an answer of ours (for `VICTORY_BVH_TRACE`).
#[cfg(feature = "diagnostics")]
pub(crate) fn holds(slot: u64) -> bool {
    slot < SPAN[1].load(Ordering::Relaxed) && SLOTS.lock().unwrap_or_else(|e| e.into_inner()).held.contains_key(&slot)
}

/// For other modules' tests: `slot` holds the answer `size` as [`answer`]
/// leaves it (the test puts the answer into memory itself), until this is
/// dropped. Tests that hold take `crate::watch::one_test_at_a_time`.
#[cfg(test)]
pub(crate) struct TestHold(u64);

#[cfg(test)]
impl TestHold {
    pub(crate) fn new(slot: u64, size: u64) -> Self {
        let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        slots.held.remove(&slot);
        slots.hold(slot, size, crate::frame::current(), hold_frames()).expect("room for a slot");
        SPAN[0].fetch_min(slot, Ordering::Relaxed);
        SPAN[1].fetch_max(slot + 8, Ordering::Relaxed);
        Self(slot)
    }

    /// Whether the hold stands.
    pub(crate) fn stands(&self) -> bool {
        SLOTS.lock().unwrap_or_else(|e| e.into_inner()).held.contains_key(&self.0)
    }
}

#[cfg(test)]
impl Drop for TestHold {
    fn drop(&mut self) {
        SLOTS.lock().unwrap_or_else(|e| e.into_inner()).held.remove(&self.0);
    }
}

fn put_answer(slot: u64, size: u64) {
    let bytes = size.to_le_bytes();
    // As the title's own store at the call would be.
    crate::watch::writing(slot as usize, bytes.len());
    crate::host::write_mapped(slot as *mut u8, bytes.as_ptr(), bytes.len());
}

/// Puts the queued answers `due` picks into their slots ([`Slots::store`])
/// under the slots' lock, the same discipline as [`answer`]'s store.
fn store_due(due: &dyn Fn(&Queued) -> bool, why: Why) {
    let s = {
        let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        let mapped = |slot: u64| title_bytes(slot, 8).is_some();
        let mut write = |q: &Queued, why: Why| {
            SPAN[0].fetch_min(q.slot, Ordering::Relaxed);
            SPAN[1].fetch_max(q.slot + 8, Ordering::Relaxed);
            put_answer(q.slot, q.size);
            if calls_on() {
                crate::bvh_calls::say(
                    "answer_stored",
                    format_args!("slot={} value={} at={} asked_frame={}", Hex(q.slot), q.size, why.name(), q.frame),
                );
            }
        };
        let s = slots.store(due, why, crate::frame::current(), hold_frames(), &mapped, &mut write);
        QUEUED.store(slots.queued.len(), Ordering::Release);
        s
    };
    for (i, n) in [(STORED_SUBMIT, s.submit), (STORED_FRAME_END, s.frame_end), (DROPPED, s.dropped)] {
        if n != 0 {
            COUNTS[i].fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// The title submits `lists` (`ExecuteCommandLists`, on its thread, before
/// anything of the submission is done): the answers of the builds recorded
/// into them go into their slots now, before the call returns to the title,
/// as on the console the card writes them when those lists run. With none
/// queued: one atomic load.
pub(crate) fn submitted(lists: &[crate::object::This]) {
    if QUEUED.load(Ordering::Acquire) == 0 || lists.is_empty() {
        return;
    }
    let lists: Vec<usize> = lists.iter().map(|&l| l as usize).filter(|&l| l != 0).collect();
    store_due(&|q| q.list != 0 && lists.contains(&q.list), Why::Submit);
}

/// The frame counter has just reached `frame` (`crate::frame`): the queued
/// answers whose list was not submitted in time go in ([`due_at_frame`]).
/// With none queued: one atomic load.
pub(crate) fn frame_begun(frame: u64) {
    if QUEUED.load(Ordering::Acquire) == 0 {
        return;
    }
    store_due(&|q| due_at_frame(q, frame), Why::FrameEnd);
}

type Prebuild = extern "system" fn(usize, *const u8, *const u8, *mut u64);
type Batched = extern "system" fn(usize, usize, u32, *const u8);

/// The builder's own methods (or what the title's imports were bound to
/// before), by [`BATCHED`] and [`PREBUILD`].
static REAL: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
const BATCHED: usize = 0;
const PREBUILD: usize = 1;

/// The builder's prebuild info: called through, then its bound remembered
/// for the builder and the inputs' shape (the largest told: [`Told::put`]).
extern "system" fn prebuild(this: usize, inputs: *const u8, stream: *const u8, info: *mut u64) {
    let real = REAL[PREBUILD].load(Ordering::Relaxed);
    // SAFETY: the builder's method of this signature, with the title's arguments.
    let real = unsafe { std::mem::transmute::<usize, Prebuild>(real) };
    real(this, inputs, stream, info);
    STREAMS[usize::from(!stream.is_null())].fetch_add(1, Ordering::Relaxed);
    let said = title_bytes(info as u64, 8).map(|b| qword(&b, 0));
    let read = title_bytes(inputs as u64, INPUTS_BYTES).as_deref().and_then(Inputs::parse);
    let shape = read.and_then(|i| geometries(&title_bytes, &i));
    let key = read.zip(shape.as_deref()).map(|(i, g)| told_key(this, i.key(g)));
    if let (Some(key), Some(size)) = (key, said) {
        TOLD.lock().unwrap_or_else(|e| e.into_inner()).put(key, size);
    }
    if calls_on() {
        let info = title_bytes(info as u64, 24).map(|b| [qword(&b, 0), qword(&b, 8), qword(&b, 16)]);
        let [max, scratch, update] = info.map_or([None; 3], |s| s.map(Some));
        crate::bvh_calls::say(
            "prebuild",
            format_args!(
                "{} result_max={} scratch={} update_scratch={} stream={} shape={}",
                Described(read.as_ref(), shape.as_deref()),
                Or(max),
                Or(scratch),
                Or(update),
                u8::from(!stream.is_null()),
                Or(key.map(Hex)),
            ),
        );
    }
}

/// A value, or `?` when it could not be read.
struct Or<T>(Option<T>);

impl<T: std::fmt::Display> std::fmt::Display for Or<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(v) => v.fmt(f),
            None => f.write_str("?"),
        }
    }
}

/// Inputs as the lines of `VICTORY_BVH_CALLS` give them: `level=<top|bottom>
/// flags=<hex> geometries=<n> triangles=<n> instances=<n>` (`?` for what
/// could not be read; triangles of geometry without indices are its
/// vertices over 3, as `bvh_probe` counts them).
struct Described<'a>(Option<&'a Inputs>, Option<&'a [Geometry]>);

impl std::fmt::Display for Described<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(i) = self.0 else {
            return f.write_str("level=? flags=? geometries=? triangles=? instances=?");
        };
        let level = if i.top { "top" } else { "bottom" };
        let (geometries, instances) = if i.top { (0, i.count) } else { (i.count, 0) };
        let triangles = if i.top {
            Some(0)
        } else {
            self.1.map(|g| {
                g.iter()
                    .map(|g| match *g {
                        Geometry::Triangles { index_format: 0, vertices, .. } => u64::from(vertices / 3),
                        Geometry::Triangles { indices, .. } => u64::from(indices / 3),
                        Geometry::Boxes { .. } => 0,
                    })
                    .sum::<u64>()
            })
        };
        write!(f, "level={level} flags={:#x} geometries={geometries} triangles={} instances={instances}", i.flags, Or(triangles))
    }
}

/// One `build` line per element of a batched build (`VICTORY_BVH_CALLS`):
/// `answered` is what [`answer`] put in (slot, size put in, generation, the
/// build's own bound).
fn say_builds(this: usize, count: u32, descs: u64, answered: &[(u64, u64, u64, u64)]) {
    let Some(all) = title_bytes(descs, ELEMENT_BYTES * (count as usize).min(MOST)) else {
        crate::bvh_calls::say("build_unread", format_args!("count={count} descs={}", Hex(descs)));
        return;
    };
    for e in all.chunks_exact(ELEMENT_BYTES) {
        let (dest, source, scratch) = (qword(e, 0), qword(e, 32), qword(e, 40));
        let inputs = Inputs::parse(&e[8..]);
        let shape = inputs.and_then(|i| geometries(&title_bytes, &i));
        let key = inputs.zip(shape.as_deref()).map(|(i, g)| told_key(this, i.key(g)));
        // The first postbuild-info desc of the compacted-size kind.
        let (posts, posts_at) = (dword(e, 48), qword(e, 56));
        let slot = (1..=8)
            .contains(&posts)
            .then(|| title_bytes(posts_at, POSTBUILD_DESC_BYTES * posts as usize))
            .flatten()
            .and_then(|p| p.chunks_exact(POSTBUILD_DESC_BYTES).find(|p| dword(p, 8) == COMPACTED_SIZE).map(|p| qword(p, 0)))
            .unwrap_or(0);
        let (put, own) = answered.iter().find(|a| slot != 0 && a.0 == slot).map_or((0, 0), |a| (a.1, a.3));
        let bound = if own != 0 { Some(own) } else { key.and_then(|k| TOLD.lock().unwrap_or_else(|e| e.into_inner()).sizes.get(&k).copied()) };
        let flags = inputs.map_or(0, |i| i.flags);
        crate::bvh_calls::say(
            "build",
            format_args!(
                "{} dest={} source={} update={} scratch={} bound={} size_slot={} size_answered={put} size_own={own} posts={posts} shape={}",
                Described(inputs.as_ref(), shape.as_deref()),
                Hex(dest),
                Hex(source),
                u8::from(flags & PERFORM_UPDATE != 0),
                Hex(scratch),
                Or(bound),
                Hex(slot),
                Or(key.map(Hex)),
            ),
        );
    }
}

/// The bound of a structure of the inputs at `at` (of shape `key`) built by
/// `this`: remembered from the title's prebuild calls, else asked of the
/// builder again (only when the title was seen to ask without a stream desc
/// alone, so that the call asked is the title's own form). Where the title
/// passes stream descs, the remembered size is the largest told for any of
/// them ([`Told::put`]): what a stream desc changes in a size is not known
/// (its layout is not public), and the batched build names none we read.
fn bound(this: usize, key: Option<u64>, at: u64) -> Option<u64> {
    let told = key.and_then(|k| TOLD.lock().unwrap_or_else(|e| e.into_inner()).sizes.get(&told_key(this, k)).copied());
    if let Some(size) = told {
        return Some(size);
    }
    let real = REAL[PREBUILD].load(Ordering::Relaxed);
    if real == 0 || STREAMS[0].load(Ordering::Relaxed) == 0 || STREAMS[1].load(Ordering::Relaxed) != 0 {
        return None;
    }
    let mut info = [0u64; 3];
    // SAFETY: the builder's method, with the builder the title calls and the
    // inputs it passed to the batched build.
    let real = unsafe { std::mem::transmute::<usize, Prebuild>(real) };
    real(this, at as *const u8, std::ptr::null(), info.as_mut_ptr());
    Some(info[0])
}

/// Answers the compacted sizes a batch recorded into `list` asks; returns
/// what went where (slot, the size put in, its generation:
/// [`Hold::generation`], the build's own bound). The size put in is raised
/// over the slot's previous asks ([`Slots::over`]) and is what is held and
/// compared with from then on, in either way of storing. With [`AnswerAt::Submit`] an answer is
/// queued, and goes in when the title submits `list` ([`submitted`]) or at
/// the frame-end fallback ([`frame_begun`]); with [`AnswerAt::Call`] (or the
/// queue full) it is held and put now. Either way under the slots' lock,
/// which a copy-back that writes the slot holds across its write
/// ([`keep_answers`]): neither goes over the other half done.
fn answer(this: usize, list: usize, count: u32, descs: u64) -> Vec<(u64, u64, u64, u64)> {
    let p = plan(&title_bytes, count, descs, &mut |key, at| bound(this, key, at));
    let frame = crate::frame::current();
    let submit = answer_at() == AnswerAt::Submit;
    let over = answer_over();
    let mut answered = Vec::with_capacity(p.answers.len());
    let mut at_call = 0;
    let (mut raised, mut raised_bytes) = (0u64, 0u64);
    {
        let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        for slot in &p.others {
            if slots.held.remove(slot).is_some() {
                hold_end(*slot, "other_ask");
            }
        }
        for &(slot, own) in &p.answers {
            if title_bytes(slot, 8).is_none() {
                if slots.held.remove(&slot).is_some() {
                    hold_end(slot, "unmapped");
                }
                continue;
            }
            let size = slots.over(slot, own, frame, over);
            let (raise, raise_bytes) = (u64::from(size > own), size - own);
            if submit && let Some(generation) = slots.queue(slot, size, list, frame) {
                answered.push((slot, size, generation, own));
                (raised, raised_bytes) = (raised + raise, raised_bytes + raise_bytes);
                continue;
            }
            let Some(generation) = slots.hold(slot, size, frame, hold_frames()) else {
                continue;
            };
            SPAN[0].fetch_min(slot, Ordering::Relaxed);
            SPAN[1].fetch_max(slot + 8, Ordering::Relaxed);
            put_answer(slot, size);
            answered.push((slot, size, generation, own));
            (raised, raised_bytes) = (raised + raise, raised_bytes + raise_bytes);
            at_call += 1;
        }
        QUEUED.store(slots.queued.len(), Ordering::Release);
    }
    for (i, n) in [(STORED_CALL, at_call), (RAISED, raised), (RAISED_BYTES, raised_bytes)] {
        if n != 0 {
            COUNTS[i].fetch_add(n, Ordering::Relaxed);
        }
    }
    if !answered.is_empty() || p.unknown != 0 {
        let before = COUNTS[ANSWERED].fetch_add(answered.len() as u64, Ordering::Relaxed);
        let unknown = COUNTS[UNKNOWN].fetch_add(p.unknown, Ordering::Relaxed) + p.unknown;
        let bytes: u64 = answered.iter().map(|a| a.1).sum();
        let answered_bytes = COUNTS[ANSWERED_BYTES].fetch_add(bytes, Ordering::Relaxed) + bytes;
        let now = before + answered.len() as u64;
        // At 1, 2, 4, ... and every 1000 answers.
        if (before + 1..=now).any(|n| n.is_power_of_two() || n.is_multiple_of(1000)) {
            let count = |i: usize| COUNTS[i].load(Ordering::Relaxed);
            let (kept_answered, kept_stored) = (count(KEPT_ANSWERED_BYTES), count(KEPT_STORED_BYTES));
            tracing::info!(
                answered = now,
                unknown,
                kept_out = count(KEPT),
                answered_bytes,
                kept_answered_bytes = kept_answered,
                kept_compacted_bytes = kept_stored,
                extra_reserved_bytes = kept_answered.saturating_sub(kept_stored),
                ended_by_other_write = count(OVERWRITTEN),
                ended_by_age = count(EXPIRED),
                stored_at_call = count(STORED_CALL),
                stored_at_submit = count(STORED_SUBMIT),
                stored_at_frame_end = count(STORED_FRAME_END),
                dropped = count(DROPPED),
                waiting = QUEUED.load(Ordering::Relaxed),
                raised = count(RAISED),
                raised_bytes = count(RAISED_BYTES),
                frame,
                "compacted sizes answered at the builder's call so far (VICTORY_BVH_SIZE_ANSWER): slots answered, \
                 sizes asked whose bound was not known, the builder's late stores kept out of title memory; bytes \
                 answered, and for the slots whose late store was kept out the bytes answered against the compacted \
                 bytes the builder stored (the difference is what the title's pool reserved more); holds ended by \
                 another write into the slot (the title's, or a store that did not pass the hook) and by age \
                 (VICTORY_BVH_SIZE_HOLD); answers put into their slots at the call, at the title's submission of \
                 the build's list and at the end of the frame after the call (its list not seen submitted), answers \
                 dropped (the slot's memory gone, or too many slots held), answers waiting (VICTORY_BVH_SIZE_ANSWER_AT); \
                 answers raised over the bound of an earlier ask of the same slot, and the bytes put in over the builds' own \
                 bounds (VICTORY_BVH_SIZE_ANSWER_OVER)"
            );
        }
    }
    answered
}

/// The builder's batched build: the answers go in before the real call
/// (or are queued: [`AnswerAt::Submit`]) and again after it, should the
/// call have put something there; again only into a slot that still holds
/// that answer's generation, not one a later call (on another thread) has
/// answered since, nor one whose hold has ended. A queued answer is not its
/// slot's yet, so is not put again here: its store at the submission comes
/// after this call in any case.
extern "system" fn batched(this: usize, list: usize, count: u32, descs: *const u8) {
    let answered = if on() { answer(this, list, count, descs as u64) } else { Vec::new() };
    if calls_on() {
        say_builds(this, count, descs as u64, &answered);
    }
    let real = REAL[BATCHED].load(Ordering::Relaxed);
    // SAFETY: what the title's import was bound to, with its arguments.
    let real = unsafe { std::mem::transmute::<usize, Batched>(real) };
    real(this, list, count, descs);
    if answered.is_empty() {
        return;
    }
    let slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    for (slot, size, generation, _) in answered {
        if slots.current(slot, generation) && title_bytes(slot, 8).is_some_and(|b| qword(&b, 0) != size) {
            put_answer(slot, size);
        }
    }
}

/// Which wrapper stands for export `name`.
fn which(name: &str) -> Option<(usize, usize)> {
    match name {
        BATCHED_EXPORT => Some((BATCHED, batched as Batched as usize)),
        PREBUILD_EXPORT => Some((PREBUILD, prebuild as Prebuild as usize)),
        _ => None,
    }
}

/// The address to bind the title's import of the builder's export `name`
/// to in place of `real`, when sizes are answered (or the calls written,
/// `VICTORY_BVH_CALLS`) and it is one of the two methods involved.
pub fn wrap(name: &str, real: usize) -> Option<usize> {
    if !(on() || calls_on()) || real == 0 {
        return None;
    }
    let (i, wrapper) = which(name)?;
    REAL[i].store(real, Ordering::Relaxed);
    if on() {
        // Its INFO line, once.
        answer_at();
        tracing::info!(
            export = name,
            "structure builder: compacted sizes are answered at the call of this export (VICTORY_BVH_SIZE_ANSWER; `0` turns it off)"
        );
    } else {
        tracing::info!(export = name, "structure builder: the calls of this export are written (VICTORY_BVH_CALLS); sizes are not answered");
    }
    Some(wrapper)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Title memory made of pieces at addresses of the test's choosing.
    struct Memory(Vec<(u64, Vec<u8>)>);

    impl Memory {
        fn read(&self, at: u64, len: usize) -> Option<Vec<u8>> {
            self.0.iter().find_map(|(start, b)| {
                let from = at.checked_sub(*start)? as usize;
                b.get(from..from + len).map(<[u8]>::to_vec)
            })
        }
    }

    fn build_desc(dest: u64, flags: u32, count: u32, descs: u64, source: u64) -> Vec<u8> {
        let mut b = dest.to_le_bytes().to_vec();
        for d in [1u32, flags, count, 0] {
            b.extend(d.to_le_bytes()); // bottom level, flags, count, an array
        }
        b.extend(descs.to_le_bytes());
        b.extend(source.to_le_bytes());
        b.extend(0x1_dc00_0000u64.to_le_bytes()); // scratch
        assert_eq!(b.len(), BUILD_DESC_BYTES);
        b
    }

    fn element(desc: Vec<u8>, posts: u32, posts_at: u64) -> Vec<u8> {
        let mut b = desc;
        b.extend(u64::from(posts).to_le_bytes());
        b.extend(posts_at.to_le_bytes());
        b.extend([0u8; 16]);
        assert_eq!(b.len(), ELEMENT_BYTES);
        b
    }

    fn post(slot: u64, kind: u32) -> Vec<u8> {
        let mut b = slot.to_le_bytes().to_vec();
        b.extend(u64::from(kind).to_le_bytes());
        b
    }

    /// `n` triangle geometry descs, in an array.
    fn triangles(n: usize, indices: u32, vertices: u32) -> Vec<u8> {
        let mut b = [0u8; GEOMETRY_DESC_BYTES];
        for (at, v) in [(4, 1u32), (16, 57), (20, 6), (24, indices), (28, vertices)] {
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        b.repeat(n)
    }

    #[test]
    fn on_only_with_the_builder_unless_switched_off() {
        assert!(parse_on(Some("1"), None));
        assert!(parse_on(Some("1"), Some("1")));
        assert!(!parse_on(Some("1"), Some(" 0 ")));
        assert!(!parse_on(None, None));
        assert!(!parse_on(Some("0"), Some("1")));
    }

    #[test]
    fn only_the_two_methods_are_wrapped() {
        assert_eq!(which(BATCHED_EXPORT).map(|w| w.0), Some(BATCHED));
        assert_eq!(which(PREBUILD_EXPORT).map(|w| w.0), Some(PREBUILD));
        assert_eq!(which("?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@"), None);
    }

    #[test]
    fn shapes_follow_from_counts_not_addresses() {
        let read = |b: &Vec<u8>| Memory(vec![(0x1000, b.clone())]);
        let inputs = |flags, count| Inputs { top: false, flags, count, pointers: false, descs: 0x1000 };
        let key = |m: &Memory, i: Inputs| i.key(&geometries(&|a, l| m.read(a, l), &i).unwrap());
        let a = read(&triangles(2, 300, 120));
        let same = Memory(vec![(0x1000, triangles(2, 300, 120)), (0x9000, vec![0xFF; 8])]);
        assert_eq!(key(&a, inputs(0xa, 2)), key(&same, inputs(0xa, 2)));
        assert_ne!(key(&a, inputs(0xa, 2)), key(&read(&triangles(2, 303, 120)), inputs(0xa, 2)));
        assert_ne!(key(&a, inputs(0xa, 2)), key(&a, inputs(0xb, 2)));
        assert_ne!(key(&a, inputs(0xa, 2)), key(&a, inputs(0xa, 1)));
        // Not all geometry there: no shape.
        assert_eq!(geometries(&|at, l| a.read(at, l), &inputs(0xa, 3)), None);
    }

    #[test]
    fn a_batch_answers_compacted_slots_with_the_bound() {
        // Three elements: two of one shape each asking a compacted size, one
        // asking a compacted size and another kind of information.
        let (g1, g2) = (0x10_0000u64, 0x20_0000u64);
        let (posts, slots) = (0x30_0000u64, 0x40_0000u64);
        let elements = [
            element(build_desc(0xd_6000_0100, 0xa, 2, g1, 0), 1, posts),
            element(build_desc(0xd_6000_4100, 0xa, 1, g2, 0), 1, posts + 16),
            element(build_desc(0xd_6000_8100, 0xa, 2, g1, 0), 2, posts + 32),
            // An update without a source is no build: not looked at.
            element(build_desc(0xd_6000_c100, 0x2a, 2, g1, 0), 1, posts + 64),
        ]
        .concat();
        let post_bytes =
            [post(slots, 0), post(slots + 8, 0), post(slots + 16, 0), post(slots + 24, 3), post(slots + 32, 0)].concat();
        let m = Memory(vec![
            (0x1000, elements),
            (g1, triangles(2, 300, 120)),
            (g2, triangles(1, 30, 90)),
            (posts, post_bytes),
        ]);
        let shape_two = Inputs { top: false, flags: 0xa, count: 2, pointers: false, descs: 0 }.key(&[
            Geometry::Triangles { flags: 1, index_format: 57, vertex_format: 6, indices: 300, vertices: 120 };
            2
        ]);
        // The first shape was told; the second is asked again by its inputs'
        // address.
        let mut asked = Vec::new();
        let p = plan(&|a, l| m.read(a, l), 4, 0x1000, &mut |key, at| {
            asked.push(at);
            if key == Some(shape_two) { Some(0x2000) } else { Some(0x1000) }
        });
        assert_eq!(p.answers, [(slots, 0x2000), (slots + 8, 0x1000), (slots + 16, 0x2000)]);
        assert_eq!((p.others.as_slice(), p.unknown), (&[slots + 24][..], 0));
        assert_eq!(asked, [0x1000 + 8, 0x1000 + 88, 0x1000 + 168]);
        // A bound not known (or absurd) is no answer: the slot is the builder's.
        let p = plan(&|a, l| m.read(a, l), 2, 0x1000, &mut |_, _| Some(1 << 33));
        assert_eq!((p.answers.len(), p.others.as_slice(), p.unknown), (0, &[slots, slots + 8][..], 2));
        // A batch that cannot be read asks nothing.
        assert_eq!(plan(&|a, l| m.read(a, l), 4, 0x7000_0000, &mut |_, _| Some(1)), Plan::default());
    }

    /// Title memory of 32 bytes at [`AT`], with a slot at [`SLOT`], and the
    /// two sides as `answer` and `put_changed` use the slot table (each
    /// under the lock, which is what the real ones hold across their write).
    struct Title(std::cell::RefCell<Vec<u8>>);

    const AT: u64 = 0x5000;
    const SLOT: u64 = AT + 8;
    const MOST: u64 = 120;

    impl Title {
        fn new() -> Self {
            Self(std::cell::RefCell::new(vec![0x11; 32]))
        }

        fn bytes(&self) -> Vec<u8> {
            self.0.borrow().clone()
        }

        fn slot(&self) -> u64 {
            qword(&self.0.borrow(), (SLOT - AT) as usize)
        }

        fn write(&self, at: u64, b: &[u8]) {
            let at = (at - AT) as usize;
            self.0.borrow_mut()[at..at + b.len()].copy_from_slice(b);
        }

        /// The title's thread answers `size` in `frame`.
        fn answer(&self, s: &mut Slots, size: u64, frame: u64) -> u64 {
            let generation = s.hold(SLOT, size, frame, MOST).unwrap();
            self.write(SLOT, &size.to_le_bytes());
            generation
        }

        /// A copy-back puts `merged` over `snapshot` (read before) the
        /// way `put_changed` does: only where they differ (`exact`), or the
        /// whole of it.
        fn copy_back(&self, s: &mut Slots, snapshot: &[u8], merged: &[u8], frame: u64, exact: bool) -> Kept {
            let k = s.keep(AT, snapshot, merged, &|a, l| Memory(vec![(AT, self.bytes())]).read(a, l), frame, MOST);
            let put = k.bytes.clone().unwrap_or_else(|| merged.to_vec());
            for i in 0..put.len() {
                if !exact || put[i] != snapshot[i] {
                    self.write(AT + i as u64, &put[i..=i]);
                }
            }
            k
        }

        /// A piece lands the way `crate::land::piece` lands it: in `parts`,
        /// the card's bytes `card` where they differ from the CPU side's
        /// (`held`) go into title memory, read just before, and into `held`.
        fn land(&self, s: &mut Slots, card: &[u8], held: &mut [u8], parts: &[(usize, usize)], frame: u64) -> Landed {
            let l = {
                let mut sides = |a: usize, b: usize| (card[a..b].to_vec(), held[a..b].to_vec());
                s.keep_landed(AT, parts, &mut sides, &|a, l| Memory(vec![(AT, self.bytes())]).read(a, l), frame, MOST)
            };
            for (at, b) in &l.held {
                held[*at..*at + b.len()].copy_from_slice(b);
            }
            for &(a, b) in &l.parts {
                for i in a..b {
                    if card[i] != held[i] {
                        self.write(AT + i as u64, &card[i..=i]);
                        held[i] = card[i];
                    }
                }
            }
            l
        }
    }

    /// What shaders wrote over `snapshot`: the builder's store of `stored`
    /// into the slot (if any) and bytes beside it.
    fn shaders(snapshot: &[u8], stored: Option<u64>) -> Vec<u8> {
        let mut m = snapshot.to_vec();
        m[4..8].fill(0x22);
        m[16..20].fill(0x22);
        if let Some(v) = stored {
            m[8..16].copy_from_slice(&v.to_le_bytes());
        }
        m
    }

    #[test]
    fn a_late_store_is_kept_out_and_then_the_hold_ends() {
        let (t, mut s) = (Title::new(), Slots::default());
        // Nothing held: as it is.
        let snapshot = t.bytes();
        assert_eq!(s.keep(AT, &snapshot, &shaders(&snapshot, Some(5)), &|_, _| None, 10, MOST), Kept::default());
        t.answer(&mut s, 0x4000, 10);
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 12, true);
        assert_eq!((k.stores, k.answered, k.stored), (1, 0x4000, 0x1800));
        let b = t.bytes();
        assert_eq!((&b[4..8], t.slot(), &b[16..20]), (&[0x22; 4][..], 0x4000, &[0x22; 4][..]));
        // Its one store came: the slot is the builder's again.
        assert!(s.held.is_empty());
        let snapshot = t.bytes();
        assert_eq!(t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 13, true), Kept::default());
        assert_eq!(t.slot(), 0x1800);
    }

    #[test]
    fn a_piece_that_starts_inside_the_slot() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x1_0000_4000, 10);
        let snapshot = t.bytes();
        let merged = shaders(&snapshot, Some(0x2_0000_4000));
        let k = s.keep(SLOT + 4, &snapshot[12..], &merged[12..], &|a, l| Memory(vec![(AT, t.bytes())]).read(a, l), 11, MOST);
        let kept = k.bytes.unwrap();
        assert_eq!((&kept[..4], &kept[4..8]), (&1u32.to_le_bytes()[..], &[0x22; 4][..]));
        assert_eq!((k.stores, k.stored), (1, 0x2_0000_4000));
        // A piece after the slot: as it is.
        t.answer(&mut s, 0x4000, 12);
        let k = s.keep(SLOT + 8, &snapshot[16..], &merged[16..], &|a, l| Memory(vec![(AT, t.bytes())]).read(a, l), 12, MOST);
        assert_eq!(k, Kept::default());
    }

    /// The reviewer's interleaving: a copy-back read title memory before the
    /// answer went in. Held across the write, the lock lets the answer come
    /// only before the copy-back's keep or after its write; either way,
    /// with either way of writing, the slot ends with the answer.
    #[test]
    fn a_copy_back_from_before_an_answer_does_not_undo_it() {
        for exact in [false, true] {
            for answer_first in [true, false] {
                let (t, mut s) = (Title::new(), Slots::default());
                // An earlier answer whose store is still to come.
                t.answer(&mut s, 0x3000, 9);
                let snapshot = t.bytes();
                let merged = shaders(&snapshot, Some(0x1000));
                if answer_first {
                    t.answer(&mut s, 0x4000, 10);
                    t.copy_back(&mut s, &snapshot, &merged, 10, exact);
                } else {
                    t.copy_back(&mut s, &snapshot, &merged, 10, exact);
                    t.answer(&mut s, 0x4000, 10);
                }
                assert_eq!(t.slot(), 0x4000, "exact {exact}, answer first {answer_first}");
                // Only bytes from before the answer, no store there: kept, held.
                let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, None), 11, exact);
                assert_eq!((t.slot(), k.stores), (0x4000, 0));
                assert!(!s.held.is_empty());
            }
        }
    }

    #[test]
    fn a_slot_reused_holds_until_each_answer_has_had_its_store() {
        let (t, mut s) = (Title::new(), Slots::default());
        let first = t.answer(&mut s, 0x4000, 10);
        let second = t.answer(&mut s, 0x6000, 11);
        // The first call's put after the real call is not the slot's now.
        assert!(!s.current(SLOT, first) && s.current(SLOT, second));
        assert_eq!(s.held[&SLOT].pending, 2);
        // The first structure's store lands late, over the second answer.
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 12, true);
        assert_eq!((k.stores, t.slot()), (1, 0x6000));
        assert!(s.current(SLOT, second));
        // Then the second's: the hold ends.
        let snapshot = t.bytes();
        t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x2800)), 13, false);
        assert_eq!((t.slot(), s.held.len()), (0x6000, 0));
        // A new answer there begins a new hold.
        let third = t.answer(&mut s, 0x5000, 14);
        assert!(third > second && s.held[&SLOT].pending == 1);
    }

    #[test]
    fn a_slot_the_title_wrote_is_the_titles_again() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x4000, 10);
        // The title uses the address for something else.
        t.write(SLOT, &7u64.to_le_bytes());
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 11, true);
        assert_eq!((k.bytes, k.stores, k.overwritten), (None, 0, 1));
        assert_eq!((t.slot(), s.held.len()), (0x1800, 0));
    }

    #[test]
    fn holds_end_by_age_at_the_latest() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x4000, 10);
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 10 + MOST + 1, true);
        assert_eq!((k.bytes, k.expired), (None, 1));
        assert_eq!(t.slot(), 0x1800);
        assert_eq!((parse_frames(None), parse_frames(Some(" 300 ")), parse_frames(Some("0")), parse_frames(Some("x"))), (120, 300, 120, 120));
    }

    /// `crate::land`'s pieces: the slot is cut out of the parts while its
    /// hold stands, the bytes around it land, and the CPU side takes the
    /// card's bytes there, so that the next landing does not find the same
    /// store again.
    #[test]
    fn a_landed_piece_keeps_the_answer_out_of_its_parts() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x4000, 10);
        // The CPU side holds what title memory held before the answer.
        let mut held = vec![0x11; 32];
        // No store yet: the bytes around land, the hold stands.
        let card = shaders(&held, None);
        let l = t.land(&mut s, &card, &mut held, &[(0, 32)], 11);
        assert_eq!((l.kept.stores, l.parts.as_slice(), t.slot()), (0, &[(0, 8), (16, 32)][..], 0x4000));
        assert!(held == card && s.held[&SLOT].pending == 1);
        // The store.
        let card = shaders(&held, Some(0x1800));
        let l = t.land(&mut s, &card, &mut held, &[(0, 32)], 12);
        assert_eq!((l.kept.stores, l.kept.answered, l.kept.stored), (1, 0x4000, 0x1800));
        assert_eq!(l.parts, [(0, 8), (16, 32)]);
        let b = t.bytes();
        assert_eq!((&b[4..8], t.slot(), &b[16..20]), (&[0x22; 4][..], 0x4000, &[0x22; 4][..]));
        assert!(held == card && s.held.is_empty());
        // The same bytes again: nothing new. The builder's next store lands.
        assert_eq!(t.land(&mut s, &card, &mut held, &[(0, 32)], 13).parts, [(0, 32)]);
        assert_eq!(t.slot(), 0x4000);
        let card = shaders(&held, Some(0x2800));
        let l = t.land(&mut s, &card, &mut held, &[(0, 32)], 13);
        assert_eq!((l.kept, t.slot()), (Kept::default(), 0x2800));
    }

    /// Parts that leave out bytes of the slot (the title's newer ones):
    /// only what is in them is cut out and taken by the CPU side.
    #[test]
    fn a_landed_slot_cut_by_the_parts() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x4000, 10);
        let mut held = vec![0x11; 32];
        let card = shaders(&held, Some(0x1_2345_6789));
        let l = t.land(&mut s, &card, &mut held, &[(0, 12), (14, 32)], 11);
        assert_eq!((l.parts.as_slice(), l.kept.stores, t.slot()), (&[(0, 8), (16, 32)][..], 1, 0x4000));
        assert!(held[8..12] == card[8..12] && held[12..14] == [0x11; 2] && held[14..16] == card[14..16]);
        // A piece that begins inside the slot.
        t.answer(&mut s, 0x6000, 12);
        let card = shaders(&held, Some(0x2_0000_0001));
        let l = t.land(&mut s, &card, &mut held, &[(12, 32)], 12);
        assert_eq!((l.parts.as_slice(), l.kept.stores, t.slot()), (&[(16, 32)][..], 1, 0x6000));
    }

    /// A slot the title wrote, or held too long, is the title's again: the
    /// card's bytes land there.
    #[test]
    fn a_landed_slot_whose_hold_ends_takes_the_cards_bytes() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x4000, 10);
        t.write(SLOT, &7u64.to_le_bytes());
        let mut held = vec![0x11; 32];
        let card = shaders(&held, Some(0x1800));
        let l = t.land(&mut s, &card, &mut held, &[(0, 32)], 11);
        assert_eq!((l.kept.overwritten, l.parts.as_slice()), (1, &[(0, 32)][..]));
        assert_eq!((t.slot(), s.held.len()), (0x1800, 0));
        t.answer(&mut s, 0x4000, 20);
        let card = shaders(&held, Some(0x2800));
        let l = t.land(&mut s, &card, &mut held, &[(0, 32)], 20 + MOST + 1);
        assert_eq!((l.kept.expired, t.slot(), s.held.len()), (1, 0x2800, 0));
    }

    #[test]
    fn answers_go_in_at_the_call_unless_asked_at_submission() {
        assert_eq!(parse_at(None), AnswerAt::Call);
        assert_eq!(parse_at(Some(" Submit ")), AnswerAt::Submit);
        assert_eq!(parse_at(Some("call")), AnswerAt::Call);
        assert_eq!(parse_at(Some("later")), AnswerAt::Call);
        let over = [None, Some("0"), Some(" 3 "), Some("x"), Some("99")].map(parse_over);
        assert_eq!(over, [1, 0, 3, 1, OVER_MOST]);
    }

    /// The title asks for one slot in consecutive frames: whichever of the
    /// two answers it reads is at least the bound of the build it copies.
    #[test]
    fn an_answer_is_raised_over_the_slots_asks_of_the_frames_before() {
        // Big then small: the second goes in as the big bound.
        let mut s = Slots::default();
        assert_eq!(s.over(SLOT, 0x6000, 10, 1), 0x6000);
        assert_eq!(s.over(SLOT, 0x4000, 11, 1), 0x6000);
        // Small then big: the big one is the larger already.
        let mut s = Slots::default();
        assert_eq!(s.over(SLOT, 0x4000, 10, 1), 0x4000);
        assert_eq!(s.over(SLOT, 0x6000, 11, 1), 0x6000);
        // Two frames apart still counts; three or more do not.
        let mut s = Slots::default();
        s.over(SLOT, 0x6000, 10, 1);
        assert_eq!(s.over(SLOT, 0x4000, 12, 1), 0x6000);
        let mut s = Slots::default();
        s.over(SLOT, 0x6000, 10, 1);
        assert_eq!(s.over(SLOT, 0x4000, 13, 1), 0x4000);
        let mut s = Slots::default();
        s.over(SLOT, 0x6000, 10, 1);
        assert_eq!(s.over(SLOT, 0x4000, 20, 1), 0x4000);
        // Another slot's ask is not this one's.
        assert_eq!(s.over(SLOT + 8, 0x1000, 20, 1), 0x1000);
        // n = 0: the own bound, nothing remembered.
        let mut s = Slots::default();
        s.over(SLOT, 0x6000, 10, 0);
        assert_eq!(s.over(SLOT, 0x4000, 11, 0), 0x4000);
        assert!(s.asked.is_empty());
        // No ratchet: big, small, small with n = 1: the third is small.
        let mut s = Slots::default();
        let put: Vec<u64> = [(0x6000, 10), (0x4000, 11), (0x4000, 12)].iter().map(|&(b, f)| s.over(SLOT, b, f, 1)).collect();
        assert_eq!(put, [0x6000, 0x6000, 0x4000]);
        // With n = 2 the big one is two asks and two frames back: counted.
        let mut s = Slots::default();
        let put: Vec<u64> = [(0x6000, 10), (0x4000, 11), (0x4000, 12)].iter().map(|&(b, f)| s.over(SLOT, b, f, 2)).collect();
        assert_eq!(put, [0x6000, 0x6000, 0x6000]);
        assert_eq!(s.asked[&SLOT].len(), 2);
    }

    /// A raised answer is what is held and compared with: the builder's late
    /// stores of both builds are kept out against it, either way of storing.
    #[test]
    fn a_raised_answer_holds_the_late_stores_out() {
        // At the call.
        let (t, mut s) = (Title::new(), Slots::default());
        let first = s.over(SLOT, 0x6000, 10, 1);
        t.answer(&mut s, first, 10);
        let second = s.over(SLOT, 0x4000, 11, 1);
        assert_eq!(second, 0x6000);
        t.answer(&mut s, second, 11);
        assert_eq!((t.slot(), s.held[&SLOT].size, s.held[&SLOT].pending), (0x6000, 0x6000, 2));
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x2800)), 12, true);
        assert_eq!((k.stores, k.overwritten, k.answered, t.slot()), (1, 0, 0x6000, 0x6000));
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 13, false);
        assert_eq!((k.stores, k.overwritten, t.slot(), s.held.len()), (1, 0, 0x6000, 0));
        // At submission.
        let (t, mut s) = (Title::new(), Slots::default());
        let first = s.over(SLOT, 0x6000, 10, 1);
        t.queue(&mut s, SLOT, first, L1, 10);
        t.submit(&mut s, L1, 10);
        let second = s.over(SLOT, 0x4000, 11, 1);
        t.queue(&mut s, SLOT, second, L1, 11);
        assert_eq!(t.slot(), 0x6000);
        t.submit(&mut s, L1, 11);
        assert_eq!((t.slot(), s.held[&SLOT].size, s.held[&SLOT].pending), (0x6000, 0x6000, 2));
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x2800)), 12, true);
        assert_eq!((k.stores, k.overwritten, k.answered, t.slot()), (1, 0, 0x6000, 0x6000));
        let snapshot = t.bytes();
        let k = t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 13, false);
        assert_eq!((k.stores, k.overwritten, t.slot(), s.held.len()), (1, 0, 0x6000, 0));
    }

    /// Lists as the title names them to the builder and to `ExecuteCommandLists`.
    const L1: usize = 0x7000_1000;
    const L2: usize = 0x7000_2000;

    impl Title {
        /// The title's thread queues the answer `size` of a build recorded
        /// into `list` in `frame`.
        fn queue(&self, s: &mut Slots, slot: u64, size: u64, list: usize, frame: u64) -> u64 {
            s.queue(slot, size, list, frame).unwrap()
        }

        /// The queued answers `due` picks go in, as `store_due` puts them;
        /// the slots written, in order.
        fn store(&self, s: &mut Slots, due: &dyn Fn(&Queued) -> bool, why: Why, frame: u64) -> (Stored, Vec<(u64, u64)>) {
            let mut order = Vec::new();
            let st = s.store(due, why, frame, MOST, &|_| true, &mut |q, _| {
                self.write(q.slot, &q.size.to_le_bytes());
                order.push((q.slot, q.size));
            });
            (st, order)
        }

        /// The title submits `list`.
        fn submit(&self, s: &mut Slots, list: usize, frame: u64) -> (Stored, Vec<(u64, u64)>) {
            self.store(s, &|q| q.list == list, Why::Submit, frame)
        }

        /// The frame counter reaches `frame`.
        fn frame_begun(&self, s: &mut Slots, frame: u64) -> (Stored, Vec<(u64, u64)>) {
            self.store(s, &|q| due_at_frame(q, frame), Why::FrameEnd, frame)
        }
    }

    #[test]
    fn a_queued_answer_goes_in_when_its_list_is_submitted() {
        let (t, mut s) = (Title::new(), Slots::default());
        let other = SLOT + 16;
        let a = t.queue(&mut s, SLOT, 0x4000, L1, 10);
        t.queue(&mut s, other, 0x5000, L2, 10);
        // Recorded, not run: the slot holds what it held, nothing is held.
        assert_eq!((t.slot(), s.held.len()), (0x1111_1111_1111_1111, 0));
        // Another list's submission: not this one's.
        let (st, order) = t.submit(&mut s, L2, 10);
        assert_eq!((st.submit, order.as_slice(), t.slot()), (1, &[(other, 0x5000)][..], 0x1111_1111_1111_1111));
        let (st, order) = t.submit(&mut s, L1, 10);
        assert_eq!((st, order.as_slice()), (Stored { submit: 1, ..Stored::default() }, &[(SLOT, 0x4000)][..]));
        assert_eq!((t.slot(), s.held[&SLOT].pending, s.queued.len()), (0x4000, 1, 0));
        assert!(s.current(SLOT, a));
        // Submitted again: nothing more.
        assert_eq!(t.submit(&mut s, L1, 11).0, Stored::default());
    }

    #[test]
    fn a_slots_answers_go_in_in_the_order_of_the_calls() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.queue(&mut s, SLOT, 0x4000, L1, 10);
        let b = t.queue(&mut s, SLOT, 0x6000, L2, 10);
        // The later build's list is submitted first: the earlier answer goes
        // in before it, and the slot ends with the later one.
        let (st, order) = t.submit(&mut s, L2, 10);
        assert_eq!((st.submit, order.as_slice()), (2, &[(SLOT, 0x4000), (SLOT, 0x6000)][..]));
        assert_eq!((t.slot(), s.held[&SLOT].pending), (0x6000, 2));
        assert!(s.current(SLOT, b) && s.queued.is_empty());
        // The earlier build's list after it: nothing left, nothing undone.
        assert_eq!((t.submit(&mut s, L1, 10).0, t.slot()), (Stored::default(), 0x6000));
    }

    #[test]
    fn a_list_never_submitted_has_its_answers_put_at_a_frames_end() {
        let (t, mut s) = (Title::new(), Slots::default());
        let other = SLOT + 16;
        t.queue(&mut s, SLOT, 0x4000, L1, 10);
        // A build recorded into no list we can tie to a submission.
        t.queue(&mut s, other, 0x5000, 0, 10);
        assert_eq!(t.frame_begun(&mut s, 10).0, Stored::default());
        // The end of the call's frame: the untied answer.
        let (st, order) = t.frame_begun(&mut s, 11);
        assert_eq!((st.frame_end, order.as_slice()), (1, &[(other, 0x5000)][..]));
        assert_eq!(t.slot(), 0x1111_1111_1111_1111);
        // The end of the frame after: any, its list submitted or not.
        let (st, order) = t.frame_begun(&mut s, 12);
        assert_eq!((st, order.as_slice()), (Stored { frame_end: 1, ..Stored::default() }, &[(SLOT, 0x4000)][..]));
        assert_eq!((t.slot(), s.queued.len()), (0x4000, 0));
        // Its list submitted later: nothing more.
        assert_eq!(t.submit(&mut s, L1, 12).0, Stored::default());
        let q = |list, frame| Queued { slot: SLOT, size: 1, generation: 1, list, frame };
        assert!(!due_at_frame(&q(0, 10), 10) && due_at_frame(&q(0, 10), 11));
        assert!(!due_at_frame(&q(L1, 10), 11) && due_at_frame(&q(L1, 10), 12) && due_at_frame(&q(L1, 10), 40));
    }

    #[test]
    fn a_slot_whose_memory_is_gone_drops_its_answer() {
        let (t, mut s) = (Title::new(), Slots::default());
        t.answer(&mut s, 0x3000, 9);
        t.queue(&mut s, SLOT, 0x4000, L1, 10);
        let st = s.store(&|q| q.list == L1, Why::Submit, 10, MOST, &|_| false, &mut |_, _| panic!("written"));
        assert_eq!(st, Stored { dropped: 1, ..Stored::default() });
        assert!(s.held.is_empty() && s.queued.is_empty());
    }

    /// The case of run ab12-calls: the title builds into one slot in frames
    /// 10 and 11 (one list, reset between) and reads the slot in frame 11
    /// after recording the second build. It reads the first build's answer,
    /// as on the console. The builder's late stores of both are kept out,
    /// and our own stores never end a hold as another write would.
    #[test]
    fn two_builds_into_one_slot_in_consecutive_frames() {
        for first_store_lands_early in [true, false] {
            let (t, mut s) = (Title::new(), Slots::default());
            t.queue(&mut s, SLOT, 0x4000, L1, 10);
            t.submit(&mut s, L1, 10);
            t.queue(&mut s, SLOT, 0x6000, L1, 11);
            // The title's read in frame 11, after its call.
            assert_eq!(t.slot(), 0x4000);
            let mut kept = Kept::default();
            if first_store_lands_early {
                // The first build's store lands before the second list is
                // submitted: kept out, and that hold ends.
                let snapshot = t.bytes();
                kept.add(&t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 11, true));
                assert_eq!((t.slot(), s.held.len()), (0x4000, 0));
            }
            let (st, _) = t.submit(&mut s, L1, 11);
            assert_eq!((st.submit, t.slot()), (1, 0x6000));
            if !first_store_lands_early {
                let snapshot = t.bytes();
                kept.add(&t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x1800)), 12, true));
                assert_eq!((t.slot(), s.held[&SLOT].pending), (0x6000, 1));
            }
            // The second build's store.
            let snapshot = t.bytes();
            kept.add(&t.copy_back(&mut s, &snapshot, &shaders(&snapshot, Some(0x2800)), 12, false));
            assert_eq!((t.slot(), s.held.len()), (0x6000, 0), "early {first_store_lands_early}");
            assert_eq!((kept.stores, kept.overwritten, kept.expired), (2, 0, 0), "early {first_store_lands_early}");
        }
    }

    #[test]
    fn slots_and_told_sizes_are_bounded() {
        let mut s = Slots::default();
        for k in 0..SLOTS_MOST as u64 {
            assert!(s.hold(8 * k, 1, 1, MOST).is_some());
        }
        // Full of slots held now: no more; held long ago: let go.
        assert_eq!(s.hold(8 * SLOTS_MOST as u64, 1, 2, MOST), None);
        assert!(s.hold(8, 1, 2, MOST).is_some());
        assert!(s.hold(8 * SLOTS_MOST as u64, 1, 2 + MOST, MOST).is_some());
        assert!(s.held.len() <= 2);

        let mut told = Told::default();
        for key in 0..TOLD_MOST as u64 + 10 {
            told.put(key, key + 1);
        }
        assert_eq!((told.sizes.len(), told.order.len()), (TOLD_MOST, TOLD_MOST));
        assert_eq!((told.sizes.get(&9), told.sizes.get(&10)), (None, Some(&11)));
    }

    #[test]
    fn a_told_size_is_the_largest_for_its_builder_and_shape() {
        let mut told = Told::default();
        let (a, b) = (told_key(0x1000, 7), told_key(0x2000, 7));
        assert_ne!(a, b);
        assert_ne!(a, told_key(0x1000, 8));
        // Asked with two stream descs: the larger stays, whichever came last.
        told.put(a, 0x8000);
        told.put(a, 0x6000);
        told.put(b, 0x100);
        assert_eq!((told.sizes[&a], told.sizes[&b], told.order.len()), (0x8000, 0x100, 2));
    }
}
