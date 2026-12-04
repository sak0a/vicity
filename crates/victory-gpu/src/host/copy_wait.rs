//! Which copy a submission waits for when it waits because title memory is
//! read that a copy (or a shader) of a flight in the air put through another
//! host copy (`VICTORY_COPY_WAIT_TRACE=1`, every build; off by default).
//!
//! The frame line names such waits only as "title memory read" (and the
//! diagnostics build's blame line as "a host copy of what a copy done on the
//! card wrote"). Three checks of the submitting thread end in it:
//! `blocked_by` (a fill, a copy, a texture or a copy at its place reads what
//! flights write), `card_steps::copied_read` (a copy done on the card in
//! front of a submission's lists, stage 2) and `early::read_elsewhere` (a
//! copy at its place, kept out of title memory while flights are in the air,
//! read through another host copy). With the trace on, the check that matched
//! is asked again for what it matched, before the wait: the producing write,
//! the consumer (list, step, what asked for the refresh, program), the bytes
//! both cover, and both host copies. The wait that follows is timed against
//! it.
//!
//! In the log: the first [`FIRST`] waits of the run in full, a line each
//! ("copy wait N of the first 20: ..."), and with the frame line the
//! [`TOP`] keys (branch, the producer's 64 KiB page, the consumer's kind,
//! its program) that waited longest ("copy waits per frame ...").
//!
//! Off, each place costs one cached bool.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::shadow::Shadow;

/// Whether the trace is on (`VICTORY_COPY_WAIT_TRACE`, any value but `0`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_COPY_WAIT_TRACE"))
}

/// Waits written out in full, from the start of the run.
const FIRST: u64 = 20;
/// Keys in the periodic line.
const TOP: usize = 6;
/// Keys kept between two periodic lines, at most (more go under one).
const KEYS: usize = 256;

/// What asked for a refresh of a host copy (noted beside the list's steps
/// while the trace is on).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Asked {
    #[default]
    Unknown,
    RootView,
    RootUav,
    RootTable,
    HeapBuffers,
    Vertex,
    Index,
    Indirect,
    View,
    ByAddressDirectory,
    ByAddressWindow,
    ByAddressNumbered,
    ByAddressSmall,
    ArenaChunk,
    PlacedDestination,
    PlacedSource,
    PlacedTextureSource,
    /// The heap's buffers, put among a list's steps as it is submitted
    /// (`aside`: `take_given`, `take_coming`).
    PickedHeap,
}

impl Asked {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Asked::Unknown => "a refresh (asker not noted)",
            Asked::RootView => "a refresh for a root view",
            Asked::RootUav => "a refresh for a root unordered view",
            Asked::RootTable => "a refresh for a root table's views",
            Asked::HeapBuffers => "a refresh for the heap's buffers",
            Asked::Vertex => "a refresh for a vertex buffer",
            Asked::Index => "a refresh for an index buffer",
            Asked::Indirect => "a refresh for indirect arguments",
            Asked::View => "a refresh for a view in a table",
            Asked::ByAddressDirectory => "a refresh by address: the directory",
            Asked::ByAddressWindow => "a refresh by address: a window of a page with small buffers",
            Asked::ByAddressNumbered => "a refresh by address: a numbered title buffer",
            Asked::ByAddressSmall => "a refresh by address: a small buffer whose results come back",
            Asked::ArenaChunk => "a refresh by address: an arena chunk",
            Asked::PlacedDestination => "a refresh for a copy at its place: destination",
            Asked::PlacedSource => "a refresh for a copy at its place: source",
            Asked::PlacedTextureSource => "a refresh for a copy into a texture: source",
            Asked::PickedHeap => "a refresh for the heap's buffers, put among the list's steps at submission (aside)",
        }
    }
}

std::thread_local! {
    /// What asks for the refresh this thread asks for next.
    static ASKING: Cell<Asked> = const { Cell::new(Asked::Unknown) };
    /// What the check that is about to wait matched ([`found`]).
    static PENDING: std::cell::RefCell<Option<Found>> = const { std::cell::RefCell::new(None) };
    /// Why `card_steps` refused the submission this thread prepares.
    static REFUSED: Cell<&'static str> = const { Cell::new("") };
}

/// `card_steps` refused the submission this thread prepares, for `why`.
pub(crate) fn refused(why: &'static str) {
    if on() {
        REFUSED.set(why);
    }
}

/// Taken by the check that follows ([`refused`]).
pub(crate) fn take_refused() -> &'static str {
    REFUSED.replace("")
}

/// Changes what the wait that comes next is for, if anything.
pub(crate) fn amend(change: impl FnOnce(&mut Found)) {
    PENDING.with_borrow_mut(|p| {
        if let Some(found) = p.as_mut() {
            change(found);
        }
    });
}

/// The refresh this thread asks for next is for `what`.
#[inline]
pub(crate) fn asking(what: Asked) {
    if on() {
        ASKING.set(what);
    }
}

/// Taken by the refresh: what asked for it.
pub(crate) fn asked() -> Asked {
    ASKING.replace(Asked::Unknown)
}

/// A host copy, as the log names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostCopy {
    pub(crate) start: u64,
    pub(crate) len: u64,
    pub(crate) kind: String,
    pub(crate) id: u64,
}

impl HostCopy {
    pub(crate) fn of(shadow: &Shadow) -> HostCopy {
        let (start, len) = shadow.span();
        let mut kind = shadow.kind_name().to_owned();
        if let Some(role) = crate::memory::role_of(shadow) {
            kind.push_str(", by address: ");
            kind.push_str(role);
        }
        HostCopy { start, len, kind, id: shadow.id() }
    }

    pub(crate) fn of_arc(shadow: Option<&Arc<Shadow>>) -> HostCopy {
        shadow.map_or_else(|| HostCopy { kind: "none (title memory when it lands)".into(), ..HostCopy::default() }, |s| HostCopy::of(s))
    }

    fn say(&self) -> String {
        if self.len == 0 && self.start == 0 {
            return self.kind.clone();
        }
        format!("{:#x}+{:#x} ({}) id={}", self.start, self.len, self.kind, self.id)
    }
}

/// The write waited for.
#[derive(Clone, Debug, Default)]
pub(crate) struct Producer {
    pub(crate) what: &'static str,
    pub(crate) dst: usize,
    pub(crate) len: usize,
    /// The source, if a copy (0: not known, or none).
    pub(crate) src: usize,
    /// The submission it is in (0: not known).
    pub(crate) number: u64,
    /// Where its source bytes came from: "CPU" (known at submission),
    /// "card" (a host copy shaders write), "" not known.
    pub(crate) source: &'static str,
    /// The program bound where it was recorded, if known.
    pub(crate) by: String,
    pub(crate) copy: HostCopy,
    /// For a declared write: the step that declared it (`blocked_by`'s
    /// producer, looked up in the flight's lists).
    pub(crate) step: &'static str,
}

/// What reads it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Consumer {
    /// The step's kind, or what asked for the refresh.
    pub(crate) kind: &'static str,
    /// The list, by its address.
    pub(crate) list: usize,
    pub(crate) step: usize,
    pub(crate) program: String,
    pub(crate) at: usize,
    pub(crate) len: usize,
    pub(crate) copy: HostCopy,
}

/// A match of one of the checks.
#[derive(Clone, Debug, Default)]
pub(crate) struct Found {
    pub(crate) branch: &'static str,
    pub(crate) producer: Producer,
    pub(crate) consumer: Consumer,
    /// The bytes both cover.
    pub(crate) overlap: (usize, usize),
    /// Why the steps were not done on the card instead (`card_steps`), if it
    /// looked and refused.
    pub(crate) refused: &'static str,
    /// Why the bytes were not forwarded instead (`VICTORY_PLACED_FORWARD`),
    /// if that was looked at.
    pub(crate) unforwarded: &'static str,
}

impl Found {
    /// Aggregated under: the branch, the producer's 64 KiB page, the
    /// consumer's kind and program.
    pub(crate) fn key(&self) -> Key {
        (self.branch, self.producer.dst & !0xffff, self.consumer.kind, self.consumer.program.clone())
    }

    /// In full, for a line of the log.
    pub(crate) fn say(&self) -> String {
        let p = &self.producer;
        let c = &self.consumer;
        format!(
            "branch={}; producer: {}{}{} dst={:#x}+{:#x} src={:#x} submission={} source={} by=\"{}\" copy={}; consumer: {} list={:#x} \
             step={} program=\"{}\" read={:#x}+{:#x} copy={}; overlap={:#x}+{:#x}{}{}{}{}",
            self.branch,
            p.what,
            if p.step.is_empty() { "" } else { ", declared by " },
            p.step,
            p.dst,
            p.len,
            p.src,
            p.number,
            if p.source.is_empty() { "unknown" } else { p.source },
            p.by,
            p.copy.say(),
            c.kind,
            c.list,
            c.step,
            c.program,
            c.at,
            c.len,
            c.copy.say(),
            self.overlap.0,
            self.overlap.1.saturating_sub(self.overlap.0),
            if self.refused.is_empty() { "" } else { "; not on the card: " },
            self.refused,
            if self.unforwarded.is_empty() { "" } else { "; not forwarded: " },
            self.unforwarded,
        )
    }
}

/// The range two ranges both cover (empty if none).
pub(crate) fn overlap(a: (usize, usize), b: (usize, usize)) -> (usize, usize) {
    let (from, to) = (a.0.max(b.0), a.1.min(b.1));
    if from < to { (from, to) } else { (from, from) }
}

/// What the wait that comes next on this thread is for.
pub(crate) fn found(found: Found) {
    PENDING.with_borrow_mut(|p| *p = Some(found));
}

/// Taken by the wait (or dropped by a wait that is not for it).
pub(crate) fn take() -> Option<Found> {
    if !on() {
        return None;
    }
    PENDING.with_borrow_mut(Option::take)
}

pub(crate) type Key = (&'static str, usize, &'static str, String);

/// How often and how long since the last periodic line, with a sample.
#[derive(Default, Debug, Clone, PartialEq)]
pub(crate) struct Sum {
    pub(crate) waits: u64,
    pub(crate) us: u64,
    pub(crate) sample: String,
}

/// The waits by key since the last periodic line.
#[derive(Default, Debug)]
pub(crate) struct Tally {
    by: HashMap<Key, Sum>,
}

impl Tally {
    /// `found` (`None`: a wait the trace did not name) waited `us`.
    pub(crate) fn add(&mut self, found: Option<&Found>, us: u64) {
        let key = found.map_or_else(|| ("not traced", 0, "", String::new()), Found::key);
        let key = if self.by.len() >= KEYS && !self.by.contains_key(&key) { ("other keys", 0, "", String::new()) } else { key };
        let e = self.by.entry(key).or_default();
        e.waits += 1;
        e.us += us;
        if let Some(sample) = found
            && e.sample.is_empty()
        {
            e.sample = format!(
                "dst={:#x}+{:#x} src={:#x} read={:#x}+{:#x} overlap={:#x}+{:#x} producer copy={:#x}+{:#x} consumer copy={:#x}+{:#x}{}{}{}{}{}{}",
                sample.producer.dst,
                sample.producer.len,
                sample.producer.src,
                sample.consumer.at,
                sample.consumer.len,
                sample.overlap.0,
                sample.overlap.1.saturating_sub(sample.overlap.0),
                sample.producer.copy.start,
                sample.producer.copy.len,
                sample.consumer.copy.start,
                sample.consumer.copy.len,
                if sample.producer.step.is_empty() { "" } else { " declared by " },
                if sample.producer.step.is_empty() { String::new() } else { format!("{} (\"{}\", submission {})", sample.producer.step, sample.producer.by, sample.producer.number) },
                if sample.refused.is_empty() { "" } else { "; not on the card: " },
                sample.refused,
                if sample.unforwarded.is_empty() { "" } else { "; not forwarded: " },
                sample.unforwarded,
            );
        }
    }

    /// The `most` keys that waited longest, longest first (ties by key).
    pub(crate) fn top(&self, most: usize) -> Vec<(Key, Sum)> {
        let mut all: Vec<(Key, Sum)> = self.by.iter().map(|(k, s)| (k.clone(), s.clone())).collect();
        all.sort_by(|a, b| b.1.us.cmp(&a.1.us).then_with(|| a.0.cmp(&b.0)));
        all.truncate(most);
        all
    }

    /// All waits and their time.
    pub(crate) fn total(&self) -> (u64, u64) {
        self.by.values().fold((0, 0), |(n, us), s| (n + s.waits, us + s.us))
    }

    /// The periodic line's text after its head, for `frames` frames.
    pub(crate) fn line(&self, frames: f64) -> String {
        let (n, us) = self.total();
        let mut out = format!("{:.2} waits {:.2} ms in all", n as f64 / frames, us as f64 / 1e3 / frames);
        for (i, ((branch, page, kind, program), s)) in self.top(TOP).into_iter().enumerate() {
            out.push_str(&format!(
                " | [{}] {:.2} waits {:.2} ms branch={branch} page={page:#x} consumer={kind} program=\"{program}\" sample: {}",
                i + 1,
                s.waits as f64 / frames,
                s.us as f64 / 1e3 / frames,
                s.sample,
            ));
        }
        out
    }
}

static TALLY: Mutex<Option<Tally>> = Mutex::new(None);
static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The wait for `found` (as [`take`] gave it), for the reason named `why`,
/// took `us` microseconds.
pub(crate) fn waited(found: Option<Found>, why: &'static str, us: u64) {
    if !on() {
        return;
    }
    let n = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n <= FIRST {
        let what = found.as_ref().map_or_else(|| "branch=not traced".to_owned(), Found::say);
        tracing::info!("copy wait {n} of the first {FIRST}: waited {us} us, reason={why}; {what}");
    }
    let mut tally = TALLY.lock().unwrap_or_else(|e| e.into_inner());
    tally.get_or_insert_with(Tally::default).add(found.as_ref(), us);
}

/// For the frame line.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let tally = TALLY.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    tracing::info!(
        "copy waits per frame (VICTORY_COPY_WAIT_TRACE=1), by branch, producer page, consumer and program, longest first: {}",
        tally.line(frames.max(1e-9))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(branch: &'static str, dst: usize, kind: &'static str, program: &str) -> Found {
        Found {
            branch,
            producer: Producer { what: "a copy at its place", dst, len: 0x70, src: 0x5000, ..Producer::default() },
            consumer: Consumer { kind, program: program.into(), at: dst & !0xffff, len: 0x10000, ..Consumer::default() },
            overlap: (dst, dst + 0x70),
            refused: "",
            unforwarded: "",
        }
    }

    #[test]
    fn waits_go_under_branch_page_consumer_and_program() {
        let mut t = Tally::default();
        let a = found("read_elsewhere refresh", 0xd6ab9e4c0, Asked::ByAddressWindow.name(), "[compute 1]");
        // The same page, another place in it: the same key.
        let b = found("read_elsewhere refresh", 0xd6ab9f000, Asked::ByAddressWindow.name(), "[compute 1]");
        // Another program, another page, another branch: three more keys.
        let c = found("read_elsewhere refresh", 0xd6ab9e4c0, Asked::ByAddressWindow.name(), "[compute 2]");
        let d = found("read_elsewhere refresh", 0xd6abae4c0, Asked::ByAddressWindow.name(), "[compute 1]");
        let e = found("copied_read refresh", 0xd6ab9e4c0, Asked::ByAddressWindow.name(), "[compute 1]");
        assert_eq!(a.key(), b.key());
        t.add(Some(&a), 1000);
        t.add(Some(&b), 3000);
        t.add(Some(&c), 500);
        t.add(Some(&d), 7000);
        t.add(Some(&e), 10);
        t.add(None, 1);
        assert_eq!(t.total(), (6, 11511));
        let top = t.top(6);
        assert_eq!(top.len(), 5);
        assert_eq!(top[0].0.1, 0xd6aba0000, "the longest first");
        assert_eq!((top[1].0.1, top[1].1.waits, top[1].1.us), (0xd6ab90000, 2, 4000));
        assert!(top[1].1.sample.starts_with("dst=0xd6ab9e4c0+0x70"), "the first one's addresses: {}", top[1].1.sample);
        assert_eq!(top[4].0.0, "not traced");
        assert_eq!(t.top(2).len(), 2);
        let line = t.line(2.0);
        assert!(line.starts_with("3.00 waits 5.76 ms in all | [1] 0.50 waits 3.50 ms branch=read_elsewhere refresh page=0xd6aba0000"), "{line}");
        assert_eq!(line.matches(" | [").count(), 5);
    }

    #[test]
    fn keys_past_the_most_go_under_one() {
        let mut t = Tally::default();
        for i in 0..KEYS + 10 {
            t.add(Some(&found("b", i << 16, "k", "p")), 1);
        }
        assert_eq!(t.by.len(), KEYS + 1);
        assert_eq!(t.total(), ((KEYS + 10) as u64, (KEYS + 10) as u64));
        assert_eq!(t.by[&("other keys", 0, "", String::new())].waits, 10);
    }

    #[test]
    fn overlaps() {
        assert_eq!(overlap((0x10, 0x80), (0x40, 0x100)), (0x40, 0x80));
        assert_eq!(overlap((0x10, 0x20), (0x40, 0x100)), (0x40, 0x40));
        let f = found("b", 0x1040, "k", "p");
        assert!(f.say().contains("overlap=0x1040+0x70"), "{}", f.say());
    }

    #[test]
    fn what_asked_is_taken_once() {
        ASKING.set(Asked::Vertex);
        assert_eq!(asked(), Asked::Vertex);
        assert_eq!(asked(), Asked::Unknown);
    }
}
