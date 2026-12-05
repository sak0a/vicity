//! What a submission reads ahead of a write it stands behind, counted and
//! named (`VICTORY_EARLY_READS`).
//!
//! On the console the card and the processors share one memory: whatever
//! stands behind a write in the order of the lists reads what it wrote. Here
//! a write by shaders, or by a copy at its place in a list ([`place`]), goes
//! into one host copy of the memory, and into title memory when its flight
//! lands. What reads the same bytes through that host copy is in order on the
//! card. What reads them another way takes them from title memory while its
//! submission is prepared, and unless something waits for the landing it
//! takes what stood there before the write: another host copy that is brought
//! up to date (a window of memory outside buffers, a buffer of an overlapping
//! one, a view's own bytes, `crate::shadow::exact`), a fill of upload memory,
//! a texture, rectangles made into triangles. With nothing in the air and the
//! write in an earlier submission there is no difference, so such a read is
//! wrong only now and then, for as long as a flight happens to be in the air.
//!
//! Who waits: a fill, a texture and a title copy for everything flights in
//! the air write (`blocked_by`; a fill may be done on the card instead, out of
//! the one host copy the flights write, [`card_steps`]); a refresh for a copy
//! done on the card in front of the lists (`copied_read`). Nothing waits for
//! the rest, which is what is counted here ([`KINDS`]). The title's frames in
//! two captures have none of it but one refresh of constants (what picks its
//! views by index is not in them), so nothing is waited for by default:
//! `VICTORY_PLACED_OTHERS` does, and a run that counts some while the picture
//! breaks is what would make it the default.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use super::*;
use crate::shadow::Shadow;

/// What is counted (`VICTORY_EARLY_READS`): `1` (the default) reads of the
/// title's copies at their place, which are few (some 30 a frame) and cost
/// next to nothing to look for; `2` every kind, of whatever shaders are
/// declared to write (for a run that is to settle the question); `0` nothing.
pub(super) fn stage() -> u32 {
    static STAGE: OnceLock<u32> = OnceLock::new();
    *STAGE.get_or_init(|| match std::env::var("VICTORY_EARLY_READS").ok().as_deref() {
        Some("0") => 0,
        Some("2") => 2,
        _ => 1,
    })
}

/// Whether the lists note which program is bound where in their steps
/// ([`Programs`]).
fn names() -> bool {
    cfg!(feature = "diagnostics") || stage() > 1 || copy_wait::on()
}

/// The kinds, as the log names them.
const KINDS: [&str; 8] = [
    "through another host copy, what a copy at its place earlier in the submission put",
    "through another host copy, what a copy at its place in a flight put",
    "through another host copy, what a flight's shaders write",
    "through another host copy, what shaders earlier in the submission write",
    "by a fill of upload memory, what shaders earlier in the submission write",
    "by a texture, what shaders earlier in the submission write",
    "by a step of ours, what a flight's shaders write",
    "by a title copy or a step of ours, what shaders earlier in the submission write",
];

const PLACED: usize = 0;
pub(super) const PLACED_FLYING: usize = 1;
pub(super) const FLYING: usize = 2;
pub(super) const EARLIER: usize = 3;
pub(super) const FILL: usize = 4;
const TEXTURE: usize = 5;
const STEP_FLYING: usize = 6;
const STEP_EARLIER: usize = 7;

/// Since the last frame-rate line, by kind; those of memory shaders write in
/// place (the title's heap of 32-bit addresses, declared whole by a view of
/// all of it) apart.
static COUNTS: [[AtomicU64; KINDS.len()]; 2] = [const { [const { AtomicU64::new(0) }; KINDS.len()] }; 2];

/// Since the start, by kind (the tests').
#[cfg(test)]
static ALL: [AtomicU64; KINDS.len()] = [const { AtomicU64::new(0) }; KINDS.len()];

/// How often each pair was counted: the kind, the host copies written and
/// read through.
type Named = std::collections::HashMap<(usize, (u64, u64), (u64, u64)), u64>;
static NAMED: Mutex<Option<Named>> = Mutex::new(None);

/// Pairs named at most: each is a line of the log, and one more at 100 and
/// 10,000 times.
const MOST_NAMED: usize = 96;

/// Which program a list has bound where in its steps, for the log.
#[derive(Default)]
pub(super) struct Programs {
    names: std::collections::HashMap<usize, String, std::hash::BuildHasherDefault<AddressHash>>,
    /// From which step on, which pipeline.
    bound: Vec<(u32, usize)>,
}

impl Programs {
    /// The list, with `steps` steps so far, binds the pipeline at `pso`.
    pub(super) fn bind(&mut self, steps: usize, pso: usize, name: &str) {
        if !names() {
            return;
        }
        self.names.entry(pso).or_insert_with(|| name.to_owned());
        match self.bound.last_mut() {
            Some(last) if last.0 == steps as u32 => last.1 = pso,
            _ => self.bound.push((steps as u32, pso)),
        }
    }

    /// What is bound.
    #[cfg(feature = "diagnostics")]
    pub(super) fn last(&self) -> Option<String> {
        self.names.get(&self.bound.last()?.1).cloned()
    }

    /// For the frame recording: how many times a program was bound, the first
    /// of them and the last.
    #[cfg(feature = "diagnostics")]
    pub(super) fn said(&self) -> String {
        let name = |b: Option<&(u32, usize)>| b.and_then(|b| self.names.get(&b.1)).map_or("", String::as_str);
        format!("{} from {} to {}", self.bound.len(), name(self.bound.first()), name(self.bound.last()))
    }

    /// What was bound at `step`.
    fn at(&self, step: usize) -> String {
        if !names() {
            return String::new();
        }
        let i = self.bound.partition_point(|b| b.0 as usize <= step);
        let name = i.checked_sub(1).and_then(|i| self.names.get(&self.bound[i].1));
        name.cloned().unwrap_or_else(|| "no program of the title's".to_owned())
    }

    /// Empties the recorded bindings while keeping modest collection
    /// capacities so list resets do not churn the heap in diagnostics builds.
    pub(super) fn clear(&mut self, cap_most: usize) {
        self.names.clear();
        if self.names.capacity() > cap_most {
            self.names.shrink_to(cap_most);
        }
        self.bound.clear();
        if self.bound.capacity() > cap_most {
            self.bound.shrink_to(cap_most);
        }
    }
}

/// A write that title memory does not have yet.
struct Write {
    from: usize,
    to: usize,
    /// The host copy it goes through, by its address; 0: none (a texture that
    /// comes back, a value behind a flight).
    copy: usize,
    span: (u64, u64),
    in_place: bool,
    flying: bool,
    placed: bool,
    /// What wrote it.
    by: String,
}

/// The writes of flights ahead of a submission, and of its own lists so far,
/// that title memory does not have.
#[derive(Default)]
pub(super) struct Unlanded {
    writes: Vec<Write>,
    /// Their ranges, in order and joined.
    all: Vec<(usize, usize)>,
    /// How many of `writes` are in `all`.
    joined: usize,
    seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// The submission's number (`VICTORY_COPY_WAIT_TRACE`).
    number: u64,
}

/// The copies at their place of flights in the air. (Title memory has what it
/// took of them, so their declared writes are none that anything reads early.)
static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

struct Kept {
    from: usize,
    to: usize,
    /// The host copy it went into, by its address.
    copy: usize,
    span: (u64, u64),
    /// A fill went through it ([`place::Placed::through`]): what reads it
    /// elsewhere waits, as the fill did.
    through: bool,
    /// Title memory took it when its submission was prepared.
    taken: bool,
    /// For `VICTORY_COPY_WAIT_TRACE`: its source, whether the CPU read that
    /// at submission (else a host copy shaders write), the submission it is
    /// in, the program bound where it was recorded and its host copy (the
    /// last two only with the trace on).
    src: usize,
    cpu: bool,
    number: u64,
    by: String,
    about: Option<Box<copy_wait::HostCopy>>,
    /// With [`forward`]: the bytes it put (its source, read on the CPU at
    /// submission), and those title memory held there then.
    bytes: Option<Arc<[u8]>>,
    old: Option<Arc<[u8]>>,
}

impl Kept {
    fn producer(&self) -> copy_wait::Producer {
        copy_wait::Producer {
            what: if self.through {
                "a copy at its place, a fill went through it (VICTORY_PLACED_THROUGH)"
            } else {
                "a copy at its place (VICTORY_PLACED_OTHERS)"
            },
            dst: self.from,
            len: self.to - self.from,
            src: self.src,
            number: self.number,
            source: if self.cpu { "CPU" } else { "card" },
            by: self.by.clone(),
            copy: self.about.as_deref().cloned().unwrap_or_else(|| copy_wait::HostCopy {
                start: self.span.0,
                len: self.span.1,
                ..Default::default()
            }),
            step: "",
        }
    }
}

/// Whether `steps[i]`, a declared write, is that of the copy at its place
/// behind it: not shaders', and title memory may have taken it.
pub(super) fn of_a_copy(steps: &[Step], i: usize) -> bool {
    match (steps.get(i), steps.get(i + 1)) {
        (Some(&Step::GpuWrite(_, at, len)), Some(Step::Placed(p))) => p.dst == at && p.len == len,
        _ => false,
    }
}

/// [`KEPT`] without what has landed: `written` is what flights in the air
/// write, and a copy's destination is declared for as long as its flight is.
fn kept(written: &[(usize, usize)]) -> std::sync::MutexGuard<'static, Vec<Kept>> {
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    kept.retain(|k| touches(written, k.from, k.to));
    kept
}

/// Whether `runs` bring up to date, through another host copy than it went
/// into, bytes that a copy at its place in a flight put and title memory does
/// not have: such a submission waits for it with `VICTORY_PLACED_OTHERS=1`
/// ([`place::others`]; `2`: for whatever flights' shaders write there), and
/// always where a fill went through that copy instead of waiting.
///
/// With [`forward`] not for the copies whose bytes go to the reader instead
/// ([`forwards`]).
pub(super) fn read_elsewhere(line: &Line, runs: &[&HostList]) -> bool {
    if forward() {
        return elsewhere_forwards(line, runs).is_err();
    }
    read_elsewhere_strict(line, runs)
}

/// [`read_elsewhere`] as without [`forward`].
pub(super) fn read_elsewhere_strict(line: &Line, runs: &[&HostList]) -> bool {
    let writes: Vec<(usize, usize, usize)> = elsewhere_writes(line, None).into_iter().map(|w| w.0).collect();
    if writes.is_empty() {
        return false;
    }
    reads_any(&writes, runs, place::others() > 1)
}

/// [`read_elsewhere`] for the check the wait follows: with [`forward`], why
/// the bytes are not forwarded is counted ([`FORWARDS`]) and given.
pub(super) fn read_elsewhere_counted(line: &Line, runs: &[&HostList]) -> Option<&'static str> {
    if !forward() {
        return read_elsewhere_strict(line, runs).then_some("");
    }
    match elsewhere_forwards(line, runs) {
        Ok(_) => None,
        Err(why) => {
            FORWARDS[REFUSED + why as usize].fetch_add(1, Ordering::Relaxed);
            Some(why.name())
        }
    }
}

/// Whether a refresh of another host copy over the bytes of a copy at its
/// place in a flight, which title memory does not have yet, is given those
/// bytes after it (in the order of the submissions that copied, the bytes
/// title memory will take: those that differ from what it held when the copy
/// was prepared), instead of waiting for the flight
/// (`VICTORY_PLACED_FORWARD=1`; off by default: it waits, as before).
///
/// Why: a fill goes through such a copy (`VICTORY_PLACED_THROUGH`) and a
/// later submission brings a window outside buffers up to date over its bytes
/// (a 4 MiB window, 0xd61c00000, whose refresh covers a 0x20-byte title
/// buffer the copy writes). The copy's destination is declared by every flight that copied
/// there, so title memory never takes it at submission, and the reader waited:
/// 3.7-5.2 ms a frame in 0.26-0.30 waits (run ab17-trace-rel).
///
/// Only where the bytes are known: the copy's source was read on the CPU at
/// submission (`Placed::reads_on_cpu`); nothing in the air but such copies
/// writes them (no shader's declared write, read-back, value behind a flight,
/// texture, copy done on the card, nor a flight being landed; [`others_over`]);
/// and the reader's host copy is in the PC's memory, where the card reads what
/// the CPU puts ([`crate::shadow::Shadow::forward_into`]). Otherwise it waits
/// as before, counted by why ([`Refuse`]).
///
/// What can go wrong: a shader of the copy's flight that writes its bytes
/// through a view picked from the heap of exactly the copy's range is not
/// told apart from the copy's own declaration (`crate::picked::with` joins
/// them), and the reader gets the copy's bytes, not the shader's. A write
/// nobody declared that puts back what title memory held before the copy
/// leaves the reader's host copy with the copy's bytes until the title writes
/// those pages (its refreshes go by the write watch). The title's CPU writing
/// those bytes after the copy is as before: title memory takes the copy's
/// bytes over it when the flight lands, and so does the reader.
pub(super) fn forward() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACED_FORWARD"))
}

/// Whether `card_steps` takes a submission whose reads through another host
/// copy are all forwarded ([`forward`]) as if there were none
/// (`VICTORY_CARD_STEPS_FORWARD=1`, with `VICTORY_PLACED_FORWARD=1`; off:
/// such a submission is refused there, "what flights put through one host
/// copy is read through another", and its fills of what flights write wait).
///
/// Why: a fill of upload memory, 0x230 bytes at 0xd6a6dfc00, which flights in
/// the air are declared to write, waited 4.6-8.9 ms a frame in 0.20-0.33 waits
/// (run ab17-trace-rel; a list's step 28, under compute 36f04a4ed0ad1d9b).
/// Such a fill is what `card_steps` does on the card, out of the host copy the
/// flights write; it refused 0.19-0.23 submissions a frame, and the reason the
/// diagnostics build named for those waits (run ab14) was the read through
/// another host copy, which the forward takes care of. (The trace names it per
/// wait: "not on the card: ...".)
pub(super) fn card_forward() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    forward() && *ON.get_or_init(|| crate::switch::on("VICTORY_CARD_STEPS_FORWARD"))
}

/// Why the bytes of a copy at its place are not forwarded ([`forward`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refuse {
    /// Its source was not read on the CPU (a host copy shaders write).
    NotKnown = 0,
    /// Something else in the air writes them ([`others_over`]).
    Declared = 1,
    /// The reader's host copy is not one the CPU puts bytes into for the card.
    Reader = 2,
    /// A step of ours reads them, or shaders' writes are waited for there as
    /// well (`VICTORY_PLACED_OTHERS=2`).
    Other = 3,
}

impl Refuse {
    fn name(self) -> &'static str {
        match self {
            Refuse::NotKnown => "its source was not read on the CPU",
            Refuse::Declared => "something else in the air writes those bytes",
            Refuse::Reader => "the reader's host copy is not in the PC's memory",
            Refuse::Other => "a step of ours reads them, or VICTORY_PLACED_OTHERS=2",
        }
    }
}

/// Since the last frame-rate line ([`forward_log`]): submissions that went on
/// with forwards, the forwards, the bytes put, the bytes the reader held
/// already (not put), forwards its host copy did not take; then the checks
/// that waited, by [`Refuse`]; then submissions `card_steps` took past a
/// forward ([`card_forward`]).
pub(super) static FORWARDS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const REFUSED: usize = 5;
pub(super) const CARD_TAKEN: usize = 9;

/// A forward: `bytes` of a copy at its place, put at `at` into `reader`
/// where they differ from `old` ([`forward`]); `order`: the copy's place
/// among the copies kept, the oldest first.
pub(super) struct Forward {
    reader: Arc<Shadow>,
    at: usize,
    bytes: Arc<[u8]>,
    old: Arc<[u8]>,
    order: usize,
}

/// A copy at its place in a flight as [`forwards`] looks at it: its place
/// among those kept, the oldest first; its range, host copy (by address) and
/// submission; whether title memory took it; its bytes and those title memory
/// held, if known.
struct Candidate {
    order: usize,
    from: usize,
    to: usize,
    copy: usize,
    number: u64,
    taken: bool,
    bytes: Option<(Arc<[u8]>, Arc<[u8]>)>,
}

/// The forwards that stand for what [`read_elsewhere_strict`] matches in
/// `runs` (none if it matches nothing), in the order they are put, or why the
/// submission waits. Under the line's lock; takes the lists' steps (one list
/// at a time, as [`read_elsewhere_strict`]) and [`KEPT`].
pub(super) fn forwards(line: &Line, runs: &[&HostList]) -> Result<Vec<Forward>, Refuse> {
    elsewhere_forwards(line, runs)
}

fn elsewhere_forwards(line: &Line, runs: &[&HostList]) -> Result<Vec<Forward>, Refuse> {
    if place::others() > 1 {
        return if read_elsewhere_strict(line, runs) { Err(Refuse::Other) } else { Ok(Vec::new()) };
    }
    let writes: Vec<(usize, usize, usize)> = elsewhere_writes(line, None).into_iter().map(|w| w.0).collect();
    if writes.is_empty() {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    join_ranges(&mut all, writes.iter().map(|w| (w.0, w.1)));
    // What reads them: the reader's host copy, the write (its place in
    // `writes`); each once.
    let mut reads: Vec<(Arc<Shadow>, usize)> = Vec::new();
    for list in runs {
        let deferred = list.deferred();
        for step in &deferred.copies {
            if let Step::Refresh(shadow, at, len) = step
                && touches(&all, *at, *at + *len)
                && !shadow.in_place()
            {
                for w in refresh_reads(&writes, Arc::as_ptr(shadow) as usize, *at, *at + *len) {
                    if !reads.iter().any(|r| r.1 == w && Arc::ptr_eq(&r.0, shadow)) {
                        reads.push((shadow.clone(), w));
                    }
                }
            }
        }
    }
    if reads.is_empty() {
        return Ok(Vec::new());
    }
    let kept: Vec<Candidate> = {
        let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter()
            .enumerate()
            .filter(|(_, k)| touches(&line.written, k.from, k.to))
            .map(|(order, k)| Candidate {
                order,
                from: k.from,
                to: k.to,
                copy: k.copy,
                number: k.number,
                taken: k.taken,
                bytes: k.bytes.clone().zip(k.old.clone()),
            })
            .collect()
    };
    let mut out = Vec::new();
    let mut looked: Vec<usize> = Vec::new();
    for (reader, w) in reads {
        if !reader.takes_forwards() {
            return Err(Refuse::Reader);
        }
        let (from, to, _) = writes[w];
        let put = forwarded(&kept, (from, to))?;
        if !looked.contains(&w) {
            looked.push(w);
            if others_over(line, (from, to), &kept).is_some() {
                return Err(Refuse::Declared);
            }
        }
        for c in put {
            let Some((bytes, old)) = c.bytes.clone() else { return Err(Refuse::NotKnown) };
            out.push(Forward {
                reader: reader.clone(),
                at: c.from,
                bytes,
                old,
                order: c.order,
            });
        }
    }
    order_forwards(&mut out, |f| (Arc::as_ptr(&f.reader) as usize, f.order));
    Ok(out)
}

/// Of the copies at their place in the air (`kept`), those whose bytes go
/// to a reader of `[from, to)`: every one there that title memory did not
/// take, each with its bytes known ([`Refuse::NotKnown`] else, and if there
/// is none: the write is not a copy's). One title memory took is left as it
/// is if it is older than all of them (its bytes are there, and theirs go
/// over them), and refused if it is not ([`Refuse::Declared`]).
fn forwarded(kept: &[Candidate], (from, to): (usize, usize)) -> Result<Vec<&Candidate>, Refuse> {
    let over: Vec<&Candidate> = kept.iter().filter(|c| c.from < to && from < c.to).collect();
    let put: Vec<&Candidate> = over.iter().copied().filter(|c| !c.taken).collect();
    if put.is_empty() || put.iter().any(|c| c.bytes.is_none()) {
        return Err(Refuse::NotKnown);
    }
    let first = put.iter().map(|c| c.order).min().unwrap_or(0);
    if over.iter().any(|c| c.taken && c.order > first) {
        return Err(Refuse::Declared);
    }
    Ok(put)
}

/// In the order they are put: by reader, then the oldest copy first (a later
/// copy's bytes over an earlier one's, as title memory takes them); each once.
fn order_forwards<T>(all: &mut Vec<T>, key: impl Fn(&T) -> (usize, usize)) {
    all.sort_by_key(&key);
    all.dedup_by_key(|f| key(f));
}

/// What else in the air writes `[from, to)`, if anything, besides the copies
/// at their place `kept` ([`Candidate`]): each range a flight declares there
/// must be the declaration of one of them in the same submission, and no step
/// of its lists but those copies may declare a write there.
fn others_over(line: &Line, (from, to): (usize, usize), kept: &[Candidate]) -> Option<&'static str> {
    let over = |a: usize, b: usize| a < to && from < b;
    for item in &line.line {
        match item {
            &Late::Write(at, _, bytes) if over(at, at + bytes) => return Some("a value written behind a flight"),
            Late::Run(flight) => {
                if flight.texture_back_ranges.iter().any(|&(a, b)| over(a, b)) {
                    return Some("a texture read back");
                }
                if flight.own.as_ref().is_some_and(|own| own.copies_over(from, to)) {
                    return Some("a copy done on the card");
                }
                let declared: Vec<(usize, usize, usize)> = flight
                    .back
                    .iter()
                    .flat_map(|(shadow, ranges)| ranges.iter().map(move |&(a, b)| (Arc::as_ptr(shadow) as usize, a, b)))
                    .filter(|&(_, a, b)| over(a, b))
                    .collect();
                let copies: Vec<(usize, usize, usize)> =
                    kept.iter().filter(|c| c.number == flight.number).map(|c| (c.copy, c.from, c.to)).collect();
                if let Some(why) = declared_over(&declared, &copies) {
                    return Some(why);
                }
                if !declared.is_empty() && flight.order.is_empty() {
                    return Some("its flight's steps are not known");
                }
                for &i in &flight.order {
                    let deferred = flight.lists[i].host().deferred();
                    if deferred.backs.iter().any(|&(_, at, [row, rows, pitch])| over(at, at + rows.saturating_sub(1) * pitch + row)) {
                        return Some("a read-back");
                    }
                    if !declared.is_empty() && shader_steps_over(&deferred.copies, from, to) {
                        return Some("shaders of a flight declare a write there");
                    }
                }
            }
            _ => {}
        }
    }
    line.landing.iter().any(|w| over(w.range().0, w.range().1)).then_some("a flight being landed writes there")
}

/// Of a flight's declared writes over the bytes (host copy by address, from,
/// to): one that is not that of a copy at its place of the same submission
/// (`copies`, the same).
fn declared_over(declared: &[(usize, usize, usize)], copies: &[(usize, usize, usize)]) -> Option<&'static str> {
    declared.iter().any(|d| !copies.contains(d)).then_some("shaders of a flight declare a write there")
}

/// Whether a step of `steps` declares shaders' writes over `[from, to)` that
/// are not those of a copy at its place ([`of_a_copy`]).
fn shader_steps_over(steps: &[Step], from: usize, to: usize) -> bool {
    steps.iter().enumerate().any(|(i, step)| match step {
        &Step::GpuWrite(_, at, len) => at < to && from < at + len && !of_a_copy(steps, i),
        _ => false,
    })
}

/// Puts `forwards` in, in their order ([`forward`]); just before the
/// submission's lists go to the card, after every refresh of it.
pub(super) fn put_forwards(forwards: &[Forward]) {
    if forwards.is_empty() {
        return;
    }
    FORWARDS[0].fetch_add(1, Ordering::Relaxed);
    for f in forwards {
        match f.reader.forward_into(f.at, &f.bytes, &f.old) {
            Some((put, same)) => {
                FORWARDS[1].fetch_add(1, Ordering::Relaxed);
                FORWARDS[2].fetch_add(put as u64, Ordering::Relaxed);
                FORWARDS[3].fetch_add(same as u64, Ordering::Relaxed);
            }
            None => {
                FORWARDS[4].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// For the frame-rate line, with [`forward`].
pub(super) fn forward_log(frames: f64) {
    if !forward() {
        return;
    }
    let f: Vec<f64> = FORWARDS.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "copies at their place forwarded per frame (VICTORY_PLACED_FORWARD=1): {:.2} submissions went on with forwards, {:.2} forwards, \
         {:.0} bytes put, {:.0} the reader held already, {:.2} forwards not put (shaders may write the reader there); \
         waited instead: {:.2} as {}, {:.2} as {}, {:.2} as {}, {:.2} as {}; {:.2} submissions taken to the card past a forward \
         (VICTORY_CARD_STEPS_FORWARD={})",
        f[0],
        f[1],
        f[2],
        f[3],
        f[4],
        f[REFUSED],
        Refuse::NotKnown.name(),
        f[REFUSED + 1],
        Refuse::Declared.name(),
        f[REFUSED + 2],
        Refuse::Reader.name(),
        f[REFUSED + 3],
        Refuse::Other.name(),
        f[CARD_TAKEN],
        u8::from(card_forward()),
    );
}

/// The writes [`read_elsewhere`] looks for (from, to, the host copy by its
/// address), in order, each with its place in `named` if that is given:
/// what wrote it (`VICTORY_COPY_WAIT_TRACE`).
fn elsewhere_writes(line: &Line, mut named: Option<&mut Vec<copy_wait::Producer>>) -> Vec<((usize, usize, usize), usize)> {
    let asked = place::others();
    if line.written.is_empty() {
        return Vec::new();
    }
    let mut name = |producer: &dyn Fn() -> copy_wait::Producer| {
        named.as_deref_mut().map_or(0, |n| {
            n.push(producer());
            n.len() - 1
        })
    };
    // From, to, the host copy.
    let mut writes: Vec<((usize, usize, usize), usize)> = {
        let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        let wanted = |k: &&Kept| (asked > 0 || k.through) && !k.taken && touches(&line.written, k.from, k.to);
        kept.iter().filter(wanted).map(|k| ((k.from, k.to, k.copy), name(&|| k.producer()))).collect()
    };
    if asked > 1 {
        let taken = taken_copies();
        // (Not what is written in place: the heap the constants are in is
        // declared whole, and every refresh of some would wait.)
        let mut write = |w: &card_steps::Writer| {
            let copy = w.shadow()?;
            let (from, to) = w.range();
            let key = (from, to, Arc::as_ptr(copy) as usize);
            (!copy.in_place() && !taken.contains(&key)).then(|| (key, name(&|| card_steps::producer(w))))
        };
        let flying: Vec<_> = card_steps::writers(&line.line).iter().filter_map(&mut write).collect();
        writes.extend(flying);
        let landing: Vec<_> = line.landing.iter().filter_map(&mut write).collect();
        writes.extend(landing);
        // (As the keys alone were: the first of each.)
        writes.sort_unstable();
        writes.dedup_by_key(|w| w.0);
    }
    writes
}

/// What [`read_elsewhere`] matches, for `VICTORY_COPY_WAIT_TRACE` (`None`
/// where it finds nothing).
pub(super) fn read_elsewhere_found(line: &Line, runs: &[&HostList]) -> Option<copy_wait::Found> {
    let mut producers = Vec::new();
    let named = elsewhere_writes(line, Some(&mut producers));
    let writes: Vec<(usize, usize, usize)> = named.iter().map(|w| w.0).collect();
    if writes.is_empty() {
        return None;
    }
    let (l, i, w) = reads_at(&writes, runs, place::others() > 1)?;
    let list = runs[l];
    let deferred = list.deferred();
    let (refresh, consumer) = self::consumer(list, &deferred, i);
    let (from, to, _) = writes[w];
    Some(copy_wait::Found {
        branch: if refresh { "read_elsewhere refresh" } else { "read_elsewhere host step" },
        overlap: copy_wait::overlap((from, to), (consumer.at, consumer.at + consumer.len)),
        producer: producers.get(named[w].1).cloned().unwrap_or_default(),
        consumer,
        refused: "",
        unforwarded: "",
    })
}

/// For `VICTORY_COPY_WAIT_TRACE`: what in the air declares that it writes
/// `[from, to)` (the bytes a `blocked_by` wait reads), the oldest first; with
/// how many others do so there. Under the line's lock: takes the flights'
/// lists' steps, one at a time.
pub(super) fn declarer(line: &Line, from: usize, to: usize) -> Option<copy_wait::Producer> {
    let over = |a: usize, b: usize| a < to && from < b;
    let what = "what flights in the air are declared to write";
    let mut found: Vec<copy_wait::Producer> = Vec::new();
    let plain = |step: &'static str, (a, b): (usize, usize), number: u64| copy_wait::Producer {
        what,
        dst: a,
        len: b - a,
        number,
        step,
        copy: copy_wait::HostCopy::of_arc(None),
        ..Default::default()
    };
    for item in &line.line {
        match item {
            &Late::Write(at, _, bytes) if over(at, at + bytes) => {
                found.push(plain("a value written behind a flight", (at, at + bytes), 0));
            }
            Late::Run(flight) => {
                for &(a, b) in &flight.texture_back_ranges {
                    if over(a, b) {
                        found.push(plain("a texture read back", (a, b), flight.number));
                    }
                }
                if flight.own.as_ref().is_some_and(|own| own.copies_over(from, to)) {
                    found.push(plain("a copy done on the card in front of its lists (VICTORY_CARD_STEPS=2)", (from, to), flight.number));
                }
                // The declarations its steps hold (host copy, from, to).
                let mut stepped: Vec<(usize, usize, usize)> = Vec::new();
                for &i in &flight.order {
                    let deferred = flight.lists[i].host().deferred();
                    for &(_, at, [row, rows, pitch]) in &deferred.backs {
                        let end = at + rows.saturating_sub(1) * pitch + row;
                        if over(at, end) {
                            found.push(plain("a read-back", (at, end), flight.number));
                        }
                    }
                    for (k, step) in deferred.copies.iter().enumerate() {
                        let Step::GpuWrite(shadow, at, len) = step else { continue };
                        let (at, len) = (*at, *len);
                        if !over(at, at + len) {
                            continue;
                        }
                        stepped.push((Arc::as_ptr(shadow) as usize, at, at + len));
                        let placed = match deferred.copies.get(k + 1) {
                            Some(Step::Placed(p)) if of_a_copy(&deferred.copies, k) => Some(p),
                            _ => None,
                        };
                        found.push(copy_wait::Producer {
                            what,
                            dst: at,
                            len,
                            src: placed.map_or(0, |p| p.src),
                            number: flight.number,
                            source: if placed.is_some_and(|p| p.reads_on_cpu()) { "CPU" } else { "card" },
                            by: deferred.programs.at(k),
                            copy: copy_wait::HostCopy::of(shadow),
                            step: if placed.is_some() {
                                "a copy at its place in a list (its destination)"
                            } else {
                                "a view a draw or dispatch binds (a declared write of a list)"
                            },
                        });
                    }
                }
                for (shadow, ranges) in &flight.back {
                    let key = Arc::as_ptr(shadow) as usize;
                    for &(a, b) in ranges {
                        if over(a, b) && !stepped.contains(&(key, a, b)) {
                            found.push(copy_wait::Producer {
                                copy: copy_wait::HostCopy::of(shadow),
                                source: "card",
                                ..plain(
                                    if flight.order.is_empty() {
                                        "a flight without the title's lists (steps of ours)"
                                    } else {
                                        "a view picked from a heap by index (declared at submission, crate::picked)"
                                    },
                                    (a, b),
                                    flight.number,
                                )
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for w in &line.landing {
        let (a, b) = w.range();
        if over(a, b) {
            found.push(copy_wait::Producer { step: "a flight being landed", ..card_steps::producer(w) });
        }
    }
    let more = found.len().saturating_sub(1);
    let mut first = found.into_iter().next()?;
    if more > 0 {
        first.by = format!("{} (and {more} more declarations there)", first.by);
    }
    Some(first)
}

/// For `VICTORY_COPY_WAIT_TRACE`: step `i` of `list` (whose steps are
/// `deferred`) as what reads, and whether it is a refresh (else a step of
/// ours on the CPU).
pub(super) fn consumer(list: &HostList, deferred: &Deferred, i: usize) -> (bool, copy_wait::Consumer) {
    let mut c = copy_wait::Consumer {
        list: std::ptr::from_ref(list) as usize,
        step: i,
        program: deferred.programs.at(i),
        ..Default::default()
    };
    match deferred.copies.get(i) {
        Some(Step::Refresh(shadow, at, len)) => {
            let key = (Arc::as_ptr(shadow) as usize, *at, *len);
            let asked = deferred.asked.iter().find(|a| a.0 == key).map_or(copy_wait::Asked::Unknown, |a| a.1);
            (c.kind, c.at, c.len, c.copy) = (asked.name(), *at, *len, copy_wait::HostCopy::of(shadow));
            (true, c)
        }
        Some(&Step::Host(_, (from, to))) => {
            (c.kind, c.at, c.len) = ("a step of ours on the CPU (vertices expanded, rectangles)", from, to.saturating_sub(from));
            (false, c)
        }
        _ => {
            c.kind = "another step";
            (false, c)
        }
    }
}

/// The copies of [`KEPT`] that title memory took: from, to, the host copy.
fn taken_copies() -> std::collections::HashSet<(usize, usize, usize)> {
    let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    // (A range that title memory did not take from a later copy is not here.)
    let left: std::collections::HashSet<_> = kept.iter().filter(|k| !k.taken).map(|k| (k.from, k.to, k.copy)).collect();
    kept.iter().filter(|k| k.taken).map(|k| (k.from, k.to, k.copy)).filter(|k| !left.contains(k)).collect()
}

/// Whether `runs` bring up to date, through another host copy, bytes that
/// `writes` (from, to, the host copy by its address) puts, or, if `steps`,
/// read some of them in a step of ours.
fn reads_any(writes: &[(usize, usize, usize)], runs: &[&HostList], steps: bool) -> bool {
    reads_at(writes, runs, steps).is_some()
}

/// [`reads_any`]: the first list (its place in `runs`), its step and the
/// write of `writes` it reads.
fn reads_at(writes: &[(usize, usize, usize)], runs: &[&HostList], steps: bool) -> Option<(usize, usize, usize)> {
    let mut all = Vec::new();
    join_ranges(&mut all, writes.iter().map(|w| (w.0, w.1)));
    runs.iter().enumerate().find_map(|(l, list)| reads_in(writes, &all, &list.deferred().copies, steps).map(|(i, w)| (l, i, w)))
}

/// [`reads_at`] of one list's `steps`, `all` being the ranges of `writes`
/// (in order, joined).
fn reads_in(writes: &[(usize, usize, usize)], all: &[(usize, usize)], steps: &[Step], ours: bool) -> Option<(usize, usize)> {
    steps.iter().enumerate().find_map(|(i, step)| {
        let w = match step {
            &Step::Host(_, (from, to)) if ours && touches(all, from, to) => {
                Some(writes.iter().position(|w| w.0 < to && from < w.1).unwrap_or(0))
            }
            Step::Refresh(shadow, at, len) if touches(all, *at, *at + *len) && !shadow.in_place() => {
                refresh_reads(writes, Arc::as_ptr(shadow) as usize, *at, *at + *len).next()
            }
            _ => None,
        };
        w.map(|w| (i, w))
    })
}

/// Which of `writes` a refresh of `[at, to)` of the host copy `own` (by
/// address) reads through another host copy than it went into (their places
/// in `writes`).
fn refresh_reads(writes: &[(usize, usize, usize)], own: usize, at: usize, to: usize) -> impl Iterator<Item = usize> + '_ {
    writes.iter().enumerate().filter_map(move |(i, w)| {
        (w.2 != own && w.0 < to && at < w.1
            // (Not where the flights write this copy there as well.)
            && !writes.iter().any(|o| o.2 == own && o.0 <= w.0.max(at) && w.1.min(to) <= o.1))
        .then_some(i)
    })
}

/// As [`read_elsewhere`], for a part to be prepared with those ahead of it
/// (`crate::host::joinable`): whether `next` reads so what `ahead` writes.
pub(super) fn joined_elsewhere(ahead: &[&HostList], next: &[&HostList]) -> bool {
    let asked = place::others();
    if asked == 0 {
        return false;
    }
    let mut writes: Vec<(usize, usize, usize)> = Vec::new();
    for list in ahead {
        for step in &list.deferred().copies {
            match step {
                Step::Placed(p) => writes.push((p.dst, p.dst + p.len, Arc::as_ptr(&p.shadow) as usize)),
                Step::GpuWrite(shadow, at, len) if asked > 1 && !shadow.in_place() => {
                    writes.push((*at, *at + *len, Arc::as_ptr(shadow) as usize));
                }
                _ => {}
            }
        }
    }
    writes.sort_unstable();
    writes.dedup();
    !writes.is_empty() && reads_any(&writes, next, asked > 1)
}

/// Before which of `runs` a submission is cut, so that what the rest reads on
/// the CPU of the writes ahead of it has landed, or is done on the card, when
/// the rest is prepared (`VICTORY_CUT_READS=1`; off: never, as before).
///
/// The lists of one call are prepared together, in front of the first. A fill
/// of upload memory, a texture's bytes or a copy taken on the CPU in a later
/// list, of what shaders of an earlier one write, reads what stood there
/// before them. Between calls of the title the same read waits for the flight
/// (`blocked_by`; parts prepared together, `joinable`, are refused for it: 1.7
/// to 2.1 times a frame, so the title does read that way); and
/// `VICTORY_TITLE_SUBMIT_MERGE` makes one call of up to three. Counted
/// (`VICTORY_EARLY_READS=2`) and not cut by default: no run has shown one.
pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    static ON: OnceLock<bool> = OnceLock::new();
    if runs.len() < 2 || !*ON.get_or_init(|| crate::switch::on("VICTORY_CUT_READS")) {
        return None;
    }
    cut(runs)
}

fn cut(runs: &[&HostList]) -> Option<usize> {
    let mut written: Vec<(usize, usize)> = Vec::new();
    for (i, list) in runs.iter().enumerate() {
        let deferred = list.deferred();
        let reads = |step: &Step| match step {
            &Step::Fill(_, src, len, _) => touches(&written, src, src + len),
            &Step::Copy(dst, src, len) => touches(&written, src, src + len) || touches(&written, dst, dst + len),
            Step::Texture(upload) => {
                let (at, len) = upload.staging.memory();
                touches(&written, at, at + len)
            }
            &Step::Host(_, (from, to)) => touches(&written, from, to),
            Step::Placed(p) => p.reads_on_cpu() && touches(&written, p.src, p.src + p.len),
            _ => false,
        };
        if !written.is_empty() && deferred.copies.iter().any(reads) {
            return Some(i);
        }
        // (Not what is written in place: declared whole for a view of all of
        // the heap that the constants are in.)
        let mut more: Vec<(usize, usize)> = Vec::new();
        for (k, step) in deferred.copies.iter().enumerate() {
            if let Step::GpuWrite(shadow, at, len) = step
                && !shadow.in_place()
                && !more.contains(&(*at, *at + *len))
                && !of_a_copy(&deferred.copies, k)
            {
                more.push((*at, *at + *len));
            }
        }
        join_ranges(&mut written, more);
    }
    None
}

impl Unlanded {
    /// Before the steps of a submission are done, `written` being what flights
    /// in the air write.
    pub(super) fn begin(written: &[(usize, usize)]) -> Unlanded {
        let mut out = Unlanded::default();
        {
            let kept = kept(written);
            if stage() == 0 {
                return out;
            }
            out.writes.extend(kept.iter().filter(|k| !k.taken).map(|k| Write {
                from: k.from,
                to: k.to,
                copy: k.copy,
                span: k.span,
                in_place: false,
                flying: true,
                placed: true,
                by: String::new(),
            }));
        }
        if stage() > 1 {
            out.seen.extend(kept(written).iter().map(|k| (k.from, k.to, k.copy)));
            let line = line();
            let mut add = |shadow: Option<&Arc<Shadow>>, (from, to): (usize, usize)| {
                let copy = shadow.map_or(0, |s| Arc::as_ptr(s) as usize);
                if from < to && out.seen.insert((copy, from, to)) {
                    out.writes.push(Write {
                        from,
                        to,
                        copy,
                        span: shadow.map_or((0, 0), |s| s.span()),
                        in_place: shadow.is_some_and(|s| s.in_place()),
                        flying: true,
                        placed: false,
                        by: String::new(),
                    });
                }
            };
            card_steps::writers(&line.line).iter().for_each(|w| add(w.shadow(), w.range()));
            line.landing.iter().for_each(|w| add(w.shadow(), w.range()));
            for item in &line.line {
                if let Late::Run(flight) = item {
                    flight.texture_back_ranges.iter().for_each(|&r| add(None, r));
                }
            }
            drop(line);
            out.seen.clear();
        }
        out
    }

    /// The submission is numbered `number` (`VICTORY_COPY_WAIT_TRACE`).
    pub(super) fn number(&mut self, number: u64) {
        self.number = number;
    }

    /// A copy at its place; `taken`: title memory took it.
    /// `bytes`: its source as the CPU read it, if it did.
    pub(super) fn placed(&mut self, p: &place::Placed, taken: bool, programs: &Programs, step: usize, bytes: Option<Vec<u8>>) {
        // (With `forward` those title memory took as well: a later copy's bytes
        // go to a reader only over theirs, `forwarded`.)
        if taken && stage() < 2 && place::others() < 2 && !forward() || stage() == 0 && place::others() == 0 && !p.through && !forward() {
            return;
        }
        // (What title memory holds there now: it takes the copy only when the
        // flight lands.)
        let (bytes, old) = match bytes {
            Some(bytes) if forward() && !taken && bytes.len() == p.len => {
                let mut old = vec![0u8; p.len];
                if read_into(p.dst as *const u8, &mut old) {
                    (Some(Arc::from(bytes)), Some(Arc::from(old)))
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        let (copy, span) = (Arc::as_ptr(&p.shadow) as usize, p.shadow.span());
        let (from, to, through) = (p.dst, p.dst + p.len, p.through);
        let traced = copy_wait::on();
        KEPT.lock().unwrap_or_else(|e| e.into_inner()).push(Kept {
            from,
            to,
            copy,
            span,
            through,
            taken,
            src: p.src,
            cpu: p.reads_on_cpu(),
            number: self.number,
            by: if traced { programs.at(step) } else { String::new() },
            about: traced.then(|| Box::new(copy_wait::HostCopy::of(&p.shadow))),
            bytes,
            old,
        });
        if stage() > 0 && !taken {
            self.writes.push(Write {
                from,
                to,
                copy,
                span,
                in_place: false,
                flying: false,
                placed: true,
                by: programs.at(step),
            });
        }
    }

    /// Shaders of the list write `[at, at + len)` through `shadow`. (Not for
    /// the writes a copy at its place declares: [`of_a_copy`].)
    pub(super) fn written(&mut self, shadow: &Arc<Shadow>, at: usize, len: usize, programs: &Programs, step: usize) {
        let copy = Arc::as_ptr(shadow) as usize;
        if stage() < 2 || !self.seen.insert((copy, at, at + len)) {
            return;
        }
        self.writes.push(Write {
            from: at,
            to: at + len,
            copy,
            span: shadow.span(),
            in_place: shadow.in_place(),
            flying: false,
            placed: false,
            by: programs.at(step),
        });
    }

    /// Whether any of the writes is over `[from, to)`.
    fn meets(&mut self, from: usize, to: usize) -> bool {
        if self.joined < self.writes.len() {
            let new = self.writes[self.joined..].iter().map(|w| (w.from, w.to));
            join_ranges(&mut self.all, new);
            self.joined = self.writes.len();
        }
        touches(&self.all, from, to)
    }

    /// `[at, at + len)` of `shadow` is brought up to date.
    pub(super) fn refreshed(&mut self, shadow: &Arc<Shadow>, at: usize, len: usize, programs: &Programs, step: usize) {
        if self.writes.is_empty() || !self.meets(at, at + len) || shadow.in_place() {
            return;
        }
        let own = Arc::as_ptr(shadow) as usize;
        let others = || self.writes.iter().rev().filter(|w| w.copy != own && w.from < at + len && at < w.to);
        // (Not where this copy is written as well: its bytes there are the
        // card's, whatever title memory holds.)
        let itself = |w: &Write| {
            let (from, to) = (w.from.max(at), w.to.min(at + len));
            self.writes.iter().any(|o| o.copy == own && o.from <= from && to <= o.to)
        };
        // (What a copy at its place put first: its flight declared it too.)
        let found = || others().filter(|w| !itself(w));
        if let Some(w) = found().find(|w| w.placed).or_else(|| found().next()) {
            let kind = match (w.placed, w.flying) {
                (true, false) => PLACED,
                (true, true) => PLACED_FLYING,
                (false, true) => FLYING,
                (false, false) => EARLIER,
            };
            say(kind, w, (at, len), shadow.span(), &programs.at(step));
        }
    }

    /// `step` of the list, which may read title memory on the CPU.
    pub(super) fn read(&mut self, reads: &Step, programs: &Programs, step: usize) {
        if stage() < 2 || self.writes.is_empty() {
            return;
        }
        let (kind, from, to) = match reads {
            &Step::Fill(_, src, len, _) => (FILL, src, src + len),
            &Step::Copy(_, src, len) => (STEP_EARLIER, src, src + len),
            Step::Texture(upload) => {
                let (at, len) = upload.staging.memory();
                (TEXTURE, at, at + len)
            }
            &Step::Host(_, (from, to)) if from < to => (STEP_EARLIER, from, to),
            _ => return,
        };
        if !self.meets(from, to) {
            return;
        }
        // (For what flights write all but the steps of ours waited; and for
        // copies at their place, `place::read_by`.)
        let host = matches!(reads, Step::Host(..));
        let early = |w: &&Write| w.from < to && from < w.to && !w.placed && (host || !w.flying);
        if let Some(w) = self.writes.iter().rev().find(early) {
            let kind = if w.flying { STEP_FLYING } else { kind };
            say(kind, w, (from, to - from), (from as u64, (to - from) as u64), &programs.at(step));
        }
    }
}

/// Counts a read of `read` through `reader` ahead of `w`, and names it if it
/// is new.
fn say(kind: usize, w: &Write, read: (usize, usize), reader: (u64, u64), by: &str) {
    COUNTS[usize::from(w.in_place)][kind].fetch_add(1, Ordering::Relaxed);
    // (Not what is written in place: the title's heap, declared whole.)
    #[cfg(feature = "diagnostics")]
    if !w.in_place {
        crate::flashrec::note(|| {
            format!(
                "early {kind} write {:#x}+{:#x} of {:#x} by {} read {:#x}+{:#x} of {:#x}+{:#x} by {by}",
                w.from,
                w.to - w.from,
                w.span.0,
                w.by,
                read.0,
                read.1,
                reader.0,
                reader.1
            )
        });
    }
    #[cfg(test)]
    ALL[kind].fetch_add(1, Ordering::Relaxed);
    let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
    let named = named.get_or_insert_with(Named::new);
    let key = (kind, w.span, reader);
    if !named.contains_key(&key) && named.len() >= MOST_NAMED {
        return;
    }
    let n = named.entry(key).or_insert(0);
    *n += 1;
    if !matches!(*n, 1 | 100 | 10_000) {
        return;
    }
    tracing::warn!(
        so_far = *n,
        frame = crate::frame::current(),
        write = format_args!("{:#x}+{:#x}", w.from, w.to - w.from),
        through = format_args!("{:#x}+{:#x}{}", w.span.0, w.span.1, if w.in_place { " in place" } else { "" }),
        by = w.by,
        read = format_args!("{:#x}+{:#x}", read.0, read.1),
        of = format_args!("{:#x}+{:#x}", reader.0, reader.1),
        reader = by,
        "read too early: {} (VICTORY_PLACED_OTHERS=1 waits for copies at their place, 2 for flights' shaders too)",
        KINDS[kind]
    );
}

/// For the frame-rate line.
pub(super) fn log(frames: f64) {
    aside::log(frames);
    let cut = crate::draw::CUT_TABLES.swap(0, Ordering::Relaxed);
    if cut > 0 || stage() > 1 {
        tracing::info!(
            "descriptor tables made ahead of a cut of their list and asked for behind it, per frame: {:.2} (VICTORY_CUT_TABLES=0: used, with \
             constants in memory another list may have by then)",
            cut as f64 / frames
        );
    }
    let t: [[u64; KINDS.len()]; 2] = [0, 1].map(|p: usize| COUNTS[p].each_ref().map(|c| c.swap(0, Ordering::Relaxed)));
    if stage() < 2 && t.iter().flatten().all(|&n| n == 0) {
        return;
    }
    let line = |t: &[u64; KINDS.len()]| {
        let found = t.iter().zip(KINDS).filter(|(n, _)| **n > 0);
        let some: Vec<String> = found.map(|(&n, what)| format!("{:.2} {what}", n as f64 / frames)).collect();
        if some.is_empty() { "none".to_owned() } else { some.join("; ") }
    };
    tracing::info!(
        "read too early per frame (VICTORY_EARLY_READS={}): {}; of memory shaders write in place: {}",
        stage(),
        line(&t[0]),
        line(&t[1])
    );
}

/// [`cut_for`], whatever the switch says.
#[cfg(test)]
pub(super) fn cut_of(runs: &[&HostList]) -> Option<usize> {
    cut(runs)
}

/// Reads counted since the start, by kind (the tests').
#[cfg(test)]
pub(super) fn counted() -> [u64; KINDS.len()] {
    ALL.each_ref().map(|c| c.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The match [`reads_any`] waits for, as [`reads_in`] gives it to the
    /// trace: a refresh of another host copy over a write, not of the one it
    /// went into, nor of another copy that the flights write there as well;
    /// a step of ours only if asked.
    #[test]
    fn a_refresh_of_another_host_copy_over_a_kept_write() {
        let mut side = vec![0u8; 0x3_0000];
        let window = Shadow::unbacked(0x10_0000, side.as_mut_ptr(), 0x1_0000, false);
        // SAFETY: inside `side`.
        let small = Shadow::unbacked(0x10_e4c0, unsafe { side.as_mut_ptr().add(0x1_0000) }, 0xe00, false);
        let (w, s) = (Arc::as_ptr(&window) as usize, Arc::as_ptr(&small) as usize);
        let writes = [(0x10_e4c0, 0x10_e530, s)];
        let mut all = Vec::new();
        join_ranges(&mut all, writes.iter().map(|w| (w.0, w.1)));
        let steps = [
            Step::Refresh(small.clone(), 0x10_e4c0, 0xe00),
            Step::Refresh(window.clone(), 0x10_0000, 0x8000),
            Step::Host(Box::new(|| {}), (0x10_e500, 0x10_e510)),
            Step::Refresh(window.clone(), 0x10_0000, 0x1_0000),
        ];
        assert_eq!(reads_in(&writes, &all, &steps[..2], true), None, "its own copy, and bytes beside it");
        assert_eq!(reads_in(&writes, &all, &steps, false), Some((3, 0)));
        assert_eq!(reads_in(&writes, &all, &steps, true), Some((2, 0)), "a step of ours, asked for");
        // The flights write the window there as well: its bytes are the card's.
        let both = [(0x10_e4c0, 0x10_e530, s), (0x10_e000, 0x10_f000, w)];
        let mut all = Vec::new();
        join_ranges(&mut all, both.iter().map(|w| (w.0, w.1)));
        assert_eq!(reads_in(&both, &all, &steps[1..], false), None);
        // While the small copy's refresh reads the window's write.
        assert_eq!(reads_in(&both, &all, &steps, false), Some((0, 1)));
    }

    /// The trace's keys are the writes as before: sorted, the first of each.
    #[test]
    fn named_writes_dedup_as_the_keys_did() {
        let keys = [(5, 9, 1), (1, 3, 2), (5, 9, 1), (1, 3, 1)];
        let mut plain = keys.to_vec();
        plain.sort_unstable();
        plain.dedup();
        let mut named: Vec<((usize, usize, usize), usize)> = keys.iter().copied().zip(0..).collect();
        named.sort_unstable();
        named.dedup_by_key(|w| w.0);
        assert_eq!(named.iter().map(|w| w.0).collect::<Vec<_>>(), plain);
        assert_eq!(named[2], ((5, 9, 1), 0), "the first one's producer");
    }

    fn candidate(order: usize, (from, to): (usize, usize), number: u64, taken: bool, known: bool) -> Candidate {
        let bytes: Arc<[u8]> = vec![order as u8 + 1; to - from].into();
        let old: Arc<[u8]> = vec![0; to - from].into();
        Candidate { order, from, to, copy: 7, number, taken, bytes: known.then_some((bytes, old)) }
    }

    /// The copies whose bytes go to a reader: every one over the bytes that
    /// title memory did not take, oldest first once ordered; refused where one
    /// is not known, or one title memory took is newer than one of them.
    #[test]
    fn forwarded_copies_and_why_not() {
        let kept = [
            candidate(0, (0x100, 0x120), 1, false, true),
            candidate(1, (0x200, 0x220), 1, false, true),
            candidate(2, (0x110, 0x130), 2, false, true),
        ];
        let put = forwarded(&kept, (0x100, 0x120)).unwrap();
        assert_eq!(put.iter().map(|c| c.order).collect::<Vec<_>>(), [0, 2], "both over the bytes, not the one beside");
        // Its source was not read on the CPU.
        let unknown = [candidate(0, (0x100, 0x120), 1, false, true), candidate(1, (0x100, 0x120), 2, false, false)];
        assert_eq!(forwarded(&unknown, (0x100, 0x120)).err(), Some(Refuse::NotKnown));
        // Nothing but copies title memory took: not a copy's write to give.
        let taken = [candidate(0, (0x100, 0x120), 1, true, false)];
        assert_eq!(forwarded(&taken, (0x100, 0x120)).err(), Some(Refuse::NotKnown));
        // One title memory took, older than those given: left as it is.
        let older = [candidate(0, (0x100, 0x120), 1, true, false), candidate(1, (0x100, 0x120), 2, false, true)];
        assert_eq!(forwarded(&older, (0x100, 0x120)).unwrap().len(), 1);
        // Newer: giving the older bytes would put them over its.
        let newer = [candidate(0, (0x100, 0x120), 1, false, true), candidate(1, (0x100, 0x120), 2, true, false)];
        assert_eq!(forwarded(&newer, (0x100, 0x120)).err(), Some(Refuse::Declared));
    }

    /// Put by reader, then in the order the copies were made (the later one's
    /// bytes last, over the earlier one's), each once.
    #[test]
    fn forwards_go_in_submission_order() {
        let mut all = vec![(2usize, 5usize, 'c'), (1, 9, 'b'), (1, 3, 'a'), (2, 5, 'c'), (1, 4, 'x')];
        order_forwards(&mut all, |f| (f.0, f.1));
        assert_eq!(all, [(1, 3, 'a'), (1, 4, 'x'), (1, 9, 'b'), (2, 5, 'c')]);
    }

    /// What else in the air writes the bytes: a flight's declaration that is
    /// not one of its copies at their place, and a shader's declared write in
    /// its steps.
    #[test]
    fn other_writers_over_forwarded_bytes() {
        let copies = [(7, 0x100, 0x120)];
        assert_eq!(declared_over(&[(7, 0x100, 0x120)], &copies), None);
        assert!(declared_over(&[(7, 0x100, 0x120), (8, 0x100, 0x120)], &copies).is_some(), "another host copy");
        assert!(declared_over(&[(7, 0x100, 0x140)], &copies).is_some(), "a wider range");
        assert!(declared_over(&[(7, 0x100, 0x120)], &[]).is_some(), "a copy of another submission");
        let mut side = vec![0u8; 0x1000];
        let copy = Shadow::unbacked(0x100, side.as_mut_ptr(), 0x1000, false);
        let steps = [Step::GpuWrite(copy.clone(), 0x400, 0x20)];
        assert!(!shader_steps_over(&steps, 0x100, 0x120));
        assert!(shader_steps_over(&steps, 0x410, 0x420));
    }

    /// Every write a refresh reads through another host copy, for the
    /// forwards (the check takes the first).
    #[test]
    fn a_refresh_reads_each_write_over_it() {
        let writes = [(0x100, 0x120, 1), (0x110, 0x130, 2), (0x200, 0x220, 1), (0x100, 0x140, 3)];
        let read: Vec<usize> = refresh_reads(&writes, 3, 0x100, 0x1000).collect();
        // Not the reader's own, nor those its own write covers.
        assert_eq!(read, [2]);
        let read: Vec<usize> = refresh_reads(&writes, 4, 0x118, 0x210).collect();
        assert_eq!(read, [0, 1, 2, 3]);
    }

    /// A forward into a host copy in the PC's memory: the bytes the copy
    /// changed, inside the copy.
    #[test]
    fn a_forward_lands_in_the_readers_cpu_side() {
        let mut side = vec![5u8; 0x100];
        let reader = Shadow::unbacked(0x1000, side.as_mut_ptr(), 0x100, false);
        assert!(reader.takes_forwards());
        // From before the copy's start to past its end: cut to it.
        let old = vec![5u8; 0x20];
        let mut bytes = old.clone();
        bytes[0] = 1;
        bytes[0x10] = 2;
        bytes[0x1f] = 3;
        assert_eq!(reader.forward_into(0xff0, &bytes, &old), Some((2, 0)));
        assert_eq!(reader.forward_into(0x10f0, &bytes, &old), Some((1, 0)));
        assert_eq!(reader.forward_into(0x10f0, &bytes, &old), Some((0, 1)), "held already");
        drop(reader);
        assert_eq!((side[0], side[0xf], side[0xf0]), (2, 3, 1));
        assert_eq!(side.iter().filter(|&&b| b != 5).count(), 3);
    }
}
