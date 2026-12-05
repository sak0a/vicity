//! Change 3 of the CPU study (`cpu-missing-fable.md`, "sync by tell and by
//! copy"), stages 1 and 2: the host copies' refreshes against what
//! DirectStorage and the page mapper tell of as written.
//!
//! The refreshes (`crate::shadow`'s `copy_stale`) take again every 64 KiB
//! page found written since the copy last took it. A page of the runtime's
//! table (`crate::soft`) is stamped whole, so a DirectStorage write of a few
//! KiB into it makes every window over it copy all 64 KiB again (run
//! ab39-owns8: some 2/3 of the windows' bytes, it was estimated, are pages
//! that did not change).
//!
//! Stage 1, `VICTORY_SYNC_TELL_COUNT=1` (off by default): counters, a line
//! every 5 s ([`log`]). Of what the refreshes copied, windows and buffers
//! apart: the bytes in 4 KiB parts DirectStorage or the mapper told of as
//! written since the copy last took the page; the rest of such told pages;
//! and what nobody told of, by why it was copied (the asking found it
//! written, first use, copied whole by another rule, a landing of ours).
//! The other way round: told pages no refresh took within some frames.
//!
//! Stage 2, `VICTORY_SYNC_TELL=1` (off by default; diagnostics builds:
//! `VICTORY_AB=<s>,VICTORY_SYNC_TELL` too): a window whose pages are all the
//! table's, settled (`crate::soft::settled_word`: the asking would guard
//! nothing there and answer from the stamps alone) and with no bytes coming
//! is answered from the stamps and from this module's book of which 4 KiB
//! parts each stamp covered, with no asking; only those parts are copied
//! again. Everything else goes the way it went.
//!
//! `VICTORY_SYNC_TELL_CHECK=1`: the asking stays, and is the checker. The
//! told answer is made beside it, and the bytes the told answer would have
//! left are compared before and after the old refresh; a difference is a
//! write nobody told of (said, with where and, if a guard saw it, who).
//!
//! Off (all three unset), [`recording`] is a `OnceLock` read and nothing else
//! of this runs.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use crate::watch::PAGE;

/// The parts of a page that the book keeps apart (4 KiB, as the guards'
/// journal does).
const PARTS: usize = 16;
const PART: usize = PAGE / PARTS;
const WHOLE: u16 = u16::MAX;

/// Who told of a write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Who {
    /// Nobody this module listens to (a guard, a landing of ours, the kernel).
    Other,
    /// A DirectStorage completion (`victory_hle`'s `dstorage` and `xmem`).
    Storage,
    /// A change of mapping (the runtime's table, a remap).
    Mapper,
}

impl Who {
    fn name(self) -> &'static str {
        match self {
            Who::Other => "nobody",
            Who::Storage => "DirectStorage",
            Who::Mapper => "the mapper",
        }
    }
}

/// The switches, read once.
struct Mode {
    count: bool,
    /// `VICTORY_SYNC_TELL` given (or named by `VICTORY_AB`).
    tell: bool,
    #[cfg(feature = "diagnostics")]
    bit: Option<u32>,
    check: bool,
    /// Frames after which a told page no refresh took is said.
    late: u64,
}

fn mode() -> &'static Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    MODE.get_or_init(|| {
        let set = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
        #[cfg(feature = "diagnostics")]
        let bit = crate::ab::bit("VICTORY_SYNC_TELL");
        #[cfg(feature = "diagnostics")]
        let tell = bit.is_some() || set("VICTORY_SYNC_TELL");
        #[cfg(not(feature = "diagnostics"))]
        let tell = set("VICTORY_SYNC_TELL");
        let mode = Mode {
            count: set("VICTORY_SYNC_TELL_COUNT"),
            tell,
            #[cfg(feature = "diagnostics")]
            bit,
            check: set("VICTORY_SYNC_TELL_CHECK"),
            late: std::env::var("VICTORY_SYNC_TELL_LATE_FRAMES")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&n| n > 0)
                .unwrap_or(8),
        };
        if mode.count || mode.tell || mode.check {
            ON.store(true, Relaxed);
            #[cfg(feature = "diagnostics")]
            let ab = if mode.bit.is_some() { " (A/B: VICTORY_AB)" } else { "" };
            #[cfg(not(feature = "diagnostics"))]
            let ab = "";
            tracing::info!(
                "sync by tell (change 3): counters VICTORY_SYNC_TELL_COUNT={}, told refreshes VICTORY_SYNC_TELL={}{ab}, checker \
                 VICTORY_SYNC_TELL_CHECK={} (with it the asking stays and told refreshes are only compared), told pages said late \
                 after {} frames (VICTORY_SYNC_TELL_LATE_FRAMES)",
                u8::from(mode.count),
                u8::from(mode.tell),
                u8::from(mode.check),
                mode.late,
            );
        }
        mode
    })
}

/// [`recording`], once the switches were read (the fault handler reads only
/// this: it reads no variables and allocates nothing).
static ON: AtomicBool = AtomicBool::new(false);

/// Whether anything of this module runs: what tells is noted and what the
/// refreshes copy is counted. Fixed at the first call.
pub(crate) fn recording() -> bool {
    let m = mode();
    m.count || m.tell || m.check
}

/// Whether a window's refresh is answered from what was told now (stage 2):
/// `VICTORY_SYNC_TELL=1` (or its phase of `VICTORY_AB`), and not the checker.
pub(crate) fn telling() -> bool {
    let m = mode();
    if !m.tell || m.check {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if let Some(bit) = m.bit {
        return crate::ab::on(bit);
    }
    true
}

/// Whether the told answer is only made beside the asking and compared
/// (`VICTORY_SYNC_TELL_CHECK=1`).
pub(crate) fn checking() -> bool {
    mode().check
}

/// Whether the counters run (`VICTORY_SYNC_TELL_COUNT=1`): with them also
/// the reach of root views and the table's pages compared part by part
/// ([`reach_counted`], [`table_parts_counted`]).
pub(crate) fn counting() -> bool {
    mode().count
}

// ---------------------------------------------------------------------------
// The book: per 64 KiB page, per 4 KiB part, the newest stamp and the newest
// told write. Pure, tested below.

/// What the book knows of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Page {
    /// Per part: the newest stamp of the table's (`crate::soft`'s `stamp`,
    /// `crate::watch`'s numbers) that covered it.
    any: [u64; PARTS],
    /// The number of the first stamp noted in `any` (0: none). Stamps before
    /// it are not known part by part: a copy that took the page before it
    /// takes it whole.
    any_born: u64,
    /// Per part: the newest write DirectStorage or the mapper told of.
    ext: [u64; PARTS],
    /// Who told last, and in which frame.
    who: Who,
    frame: u64,
    /// The asking after which a refresh last took the page (any copy).
    picked: u64,
    /// Whether the told write newer than `picked` was said late already.
    late: bool,
}

impl Page {
    const fn new() -> Page {
        Page { any: [0; PARTS], any_born: 0, ext: [0; PARTS], who: Who::Other, frame: 0, picked: 0, late: false }
    }
}

/// The parts of `page` (a page number) that `[at, end)` holds, a bit each.
fn parts_of(page: usize, at: usize, end: usize) -> u16 {
    let (a, b) = (at.max(page * PAGE), end.min((page + 1) * PAGE));
    if a >= b {
        return 0;
    }
    let (k0, k1) = ((a - page * PAGE) / PART, (b - page * PAGE).div_ceil(PART));
    (((1u32 << k1) - 1) & !((1u32 << k0) - 1)) as u16
}

/// The parts whose number is newer than `taken`, a bit each.
fn since(gens: &[u64; PARTS], taken: u64) -> u16 {
    (0..PARTS).filter(|&k| gens[k] > taken).fold(0, |m, k| m | 1 << k)
}

/// The bytes of `[from, to)` that lie in `parts` (a bit for each 4 KiB) of
/// `page`.
fn overlap(page: usize, parts: u16, from: usize, to: usize) -> usize {
    (0..PARTS)
        .filter(|k| parts >> k & 1 != 0)
        .map(|k| {
            let (a, b) = ((page * PAGE + k * PART).max(from), (page * PAGE + (k + 1) * PART).min(to));
            b.saturating_sub(a)
        })
        .sum()
}

/// What a stamped page's told answer copies of it again, for a copy that
/// took it after asking `taken`: `stamp` its stamp, `known` the book's first
/// stamp noted and its parts' newest. The whole page where the book does not
/// know (no stamp noted since `taken`, or a stamp newer than the book's).
fn told_parts(stamp: u64, known: Option<(u64, [u64; PARTS])>, taken: u64) -> u16 {
    if stamp <= taken {
        // (Not written since: the refresh does not ask about it.)
        return WHOLE;
    }
    match known {
        Some((born, any)) if born != 0 && taken >= born && any.iter().copied().max().unwrap_or(0) >= stamp => {
            match since(&any, taken) {
                0 => WHOLE,
                parts => parts,
            }
        }
        _ => WHOLE,
    }
}

/// Pages of the book.
struct Book {
    pages: BTreeMap<usize, Page>,
}

impl Book {
    const fn new() -> Book {
        Book { pages: BTreeMap::new() }
    }

    /// `parts` of `page` changed at `stamp`: a stamp of the table's (`any`),
    /// told by who `ext` says (and in which frame), or both.
    fn note(&mut self, page: usize, parts: u16, stamp: u64, any: bool, ext: Option<(Who, u64)>) {
        let p = self.pages.entry(page).or_insert_with(Page::new);
        if any && p.any_born == 0 {
            p.any_born = stamp;
        }
        for k in (0..PARTS).filter(|k| parts >> k & 1 != 0) {
            if any {
                p.any[k] = p.any[k].max(stamp);
            }
            if ext.is_some() {
                p.ext[k] = p.ext[k].max(stamp);
            }
        }
        if let Some((who, frame)) = ext {
            (p.who, p.frame, p.late) = (who, frame, false);
        }
    }

    /// [`Book::note`] of the bytes `[at, at + len)`, page by page.
    #[cfg(test)]
    fn note_range(&mut self, at: usize, len: usize, stamp: u64, any: bool, ext: Option<(Who, u64)>) {
        let end = at.saturating_add(len);
        for page in at / PAGE..end.div_ceil(PAGE) {
            self.note(page, parts_of(page, at, end), stamp, any, ext);
        }
    }

    /// The page left the table: its stamps are not known part by part any
    /// more.
    fn forget_any(&mut self, page: usize) {
        if let Some(p) = self.pages.get_mut(&page) {
            (p.any, p.any_born) = ([0; PARTS], 0);
        }
    }

    /// The book's knowledge of `page`'s stamps, for [`told_parts`].
    fn known(&self, page: usize) -> Option<(u64, [u64; PARTS])> {
        self.pages.get(&page).filter(|p| p.any_born != 0).map(|p| (p.any_born, p.any))
    }

    /// The parts of `page` told written after `taken`.
    fn ext_since(&self, page: usize, taken: u64) -> u16 {
        self.pages.get(&page).map_or(0, |p| since(&p.ext, taken))
    }

    /// A refresh took `page` after asking `now`.
    fn pick(&mut self, page: usize, now: u64) {
        if let Some(p) = self.pages.get_mut(&page) {
            p.picked = p.picked.max(now);
        }
    }

    /// Of the pages told written in a frame at least `frames` before `frame`
    /// that no refresh took since, those not said yet: `each` of them with
    /// the told bytes and whether a refresh ever took the page. Said once.
    fn late(&mut self, frame: u64, frames: u64, mut each: impl FnMut(usize, usize, bool)) {
        for (&page, p) in self.pages.iter_mut() {
            if p.late || p.frame.saturating_add(frames) > frame {
                continue;
            }
            let parts = since(&p.ext, p.picked);
            if parts == 0 {
                continue;
            }
            p.late = true;
            each(page, parts.count_ones() as usize * PART, p.picked != 0);
        }
    }
}

// ---------------------------------------------------------------------------
// The ledger: the book in parts of its own, each under a lock of its own (leaf
// locks: nothing is taken with one held). Taken inside the table's stamps'
// lock (`crate::soft`), never the other way round.

const SHARDS: usize = 64;
/// Pages in a part at most: past that the part is let go (what the told
/// answer then does not know it copies whole).
const SHARD_MOST: usize = 1 << 14;
static LEDGER: [Mutex<Book>; SHARDS] = [const { Mutex::new(Book::new()) }; SHARDS];

fn shard(page: usize) -> usize {
    (page >> 4) % SHARDS
}

fn book(page: usize) -> std::sync::MutexGuard<'static, Book> {
    LEDGER[shard(page)].lock().unwrap_or_else(|e| e.into_inner())
}

/// A part grown past [`SHARD_MOST`] is let go.
fn bound(book: &mut Book) {
    if book.pages.len() > SHARD_MOST {
        book.pages.clear();
        SCALARS[S_LET_GO].fetch_add(1, Relaxed);
    }
}

/// Per 256 KiB of addresses (direct-mapped): a number at or above the newest
/// told write in it. Lets a refresh skip the ledger's lock.
static EXT_NEWEST: [AtomicU64; 1 << 16] = [const { AtomicU64::new(0) }; 1 << 16];

fn ext_newest(page: usize) -> &'static AtomicU64 {
    &EXT_NEWEST[(page >> 2) % EXT_NEWEST.len()]
}

thread_local! {
    /// Who this thread is telling for now ([`title_memory_telling`], [`As`]).
    static WHO: Cell<Who> = const { Cell::new(Who::Other) };
    /// The bytes this thread's stamp covers exactly ([`exact`]): the parts of
    /// a stamped page beyond them are not stamped.
    static EXACT: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// The longest told write noted page by page; longer ones are counted only.
const TOLD_MOST: usize = 64 << 20;

/// Inside `crate::soft`'s `stamp`, with the stamps' lock held, the number it
/// stamped `pages` (page numbers, in order) with: noted, the parts this
/// thread's write covers ([`exact`]) where it stamps for one, else whole; as
/// told too if a teller is on this thread.
pub(crate) fn stamped(pages: &[usize], now: u64) {
    if pages.is_empty() {
        return;
    }
    let (at, end) = EXACT.get();
    let who = WHO.get();
    let ext = (who != Who::Other).then(|| (who, crate::frame::current()));
    let mut i = 0;
    while i < pages.len() {
        let s = shard(pages[i]);
        let mut book = book(pages[i]);
        while i < pages.len() && shard(pages[i]) == s {
            let page = pages[i];
            let parts = match parts_of(page, at, end) {
                0 => WHOLE,
                parts => parts,
            };
            if ext.is_some() {
                ext_newest(page).fetch_max(now, Relaxed);
            }
            book.note(page, parts, now, true, ext);
            i += 1;
        }
        bound(&mut book);
    }
}

/// Inside `crate::soft`'s `unstamp`, the stamps' lock held: `pages` left the
/// table.
pub(crate) fn unstamped(pages: &[usize]) {
    for &page in pages {
        book(page).forget_any(page);
    }
}

/// Until dropped: what this thread stamps is the bytes `[at, at + len)`
/// changed (`crate::soft::bytes_changed`), not the whole pages.
pub(crate) struct Exact(Option<(usize, usize)>);

pub(crate) fn exact(at: usize, len: usize) -> Exact {
    if !recording() {
        return Exact(None);
    }
    Exact(Some(EXACT.replace((at, at.saturating_add(len)))))
}

impl Drop for Exact {
    fn drop(&mut self) {
        if let Some(was) = self.0 {
            EXACT.set(was);
        }
    }
}

/// Until dropped: what this thread stamps is told by `who`.
pub(crate) struct As(Option<Who>);

pub(crate) fn as_who(who: Who) -> As {
    if !recording() {
        return As(None);
    }
    As(Some(WHO.replace(who)))
}

impl Drop for As {
    fn drop(&mut self) {
        if let Some(was) = self.0 {
            WHO.set(was);
        }
    }
}

/// What [`title_memory_telling`] returns.
pub struct Telling(Option<(usize, usize, u64, Who)>, (usize, usize));

/// DirectStorage's bytes `[at, at + len)` are there, and the runtime tells
/// the GPU side of them (`kernel_will_write`, `title_memory_written`) until
/// what this returns is dropped: what is stamped meanwhile on this thread is
/// told by DirectStorage, and the range is noted told when it is dropped
/// (`VICTORY_SYNC_TELL_COUNT`, `VICTORY_SYNC_TELL`; nothing without them).
/// Round 16, always: the read is noted now (`crate::streamed`), and handed to
/// `VICTORY_COPY_AHEAD` once the telling is done, at the drop.
pub fn title_memory_telling(at: usize, len: usize) -> Telling {
    crate::streamed::landed(at, len);
    if len == 0 || !recording() {
        return Telling(None, (at, len));
    }
    // Numbered now, the bytes being there: an asking numbered after this
    // found them; one numbered before did not.
    let stamp = crate::watch::asked_now() + 1;
    Telling(Some((at, len, stamp, WHO.replace(Who::Storage))), (at, len))
}

impl Drop for Telling {
    fn drop(&mut self) {
        if let Some((at, len, stamp, was)) = self.0.take() {
            WHO.set(was);
            told_at(at, len, stamp, Who::Storage);
        }
        let (at, len) = self.1;
        if len != 0 {
            crate::shadow::copy_streamed(at, len);
        }
    }
}

/// `who` tells of `[at, at + len)` as changed now (a mapping: `crate::watch`'s
/// `title_memory_remapped`).
pub(crate) fn told(at: usize, len: usize, who: Who) {
    if len == 0 || !recording() {
        return;
    }
    told_at(at, len, crate::watch::asked_now() + 1, who);
}

fn told_at(at: usize, len: usize, stamp: u64, who: Who) {
    SCALARS[if who == Who::Storage { S_TOLD_STORAGE } else { S_TOLD_MAPPER }].fetch_add(len as u64, Relaxed);
    if len > TOLD_MOST {
        SCALARS[S_TOLD_LONG].fetch_add(1, Relaxed);
        return;
    }
    let end = at.saturating_add(len);
    let frame = crate::frame::current();
    let (mut page, last) = (at / PAGE, end.div_ceil(PAGE));
    while page < last {
        let s = shard(page);
        let mut book = book(page);
        while page < last && shard(page) == s {
            ext_newest(page).fetch_max(stamp, Relaxed);
            book.note(page, parts_of(page, at, end), stamp, false, Some((who, frame)));
            page += 1;
        }
        bound(&mut book);
    }
}

// ---------------------------------------------------------------------------
// Who wrote: the guards' faults (`crate::watch`'s handler), by block.

const WRITERS: usize = 4096;
/// Per slot (block number direct-mapped): block + 1, the writer's code
/// address, its thread. Written with no lock from the fault handler; read for
/// the lines (a torn slot says a wrong writer, never a wrong count).
static WRITER: [[AtomicU64; 3]; WRITERS] = [const { [const { AtomicU64::new(0) }; 3] }; WRITERS];

/// A write of the title's at `at`, by code at `rip`, opened a guarded block
/// (in the fault handler: no lock, no allocation).
pub(crate) fn faulted(at: usize, rip: usize) {
    if !ON.load(Relaxed) {
        return;
    }
    let block = at / PAGE;
    // SAFETY: a plain call.
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let slot = &WRITER[block % WRITERS];
    slot[1].store(rip as u64, Relaxed);
    slot[2].store(u64::from(tid), Relaxed);
    slot[0].store(block as u64 + 1, Relaxed);
}

/// The last guard fault seen in block `page` (code address, thread), if its
/// slot still holds it.
fn writer_of(page: usize) -> Option<(usize, u32)> {
    let slot = &WRITER[page % WRITERS];
    (slot[0].load(Relaxed) == page as u64 + 1).then(|| (slot[1].load(Relaxed) as usize, slot[2].load(Relaxed) as u32))
}

/// Who wrote `page` or another address of its physical page, as the guards
/// saw it last.
fn writer_text(page: usize) -> String {
    let at = page * PAGE;
    let mut blocks = vec![page];
    blocks.extend(
        crate::inplace::shown_elsewhere_up_to(at, at + PAGE, 8)
            .into_iter()
            .flat_map(|(_, others)| others)
            .map(|other| other / PAGE),
    );
    blocks
        .into_iter()
        .find_map(|block| writer_of(block).map(|w| (block, w)))
        .map_or_else(
            || "not seen by a guard".to_string(),
            |(block, (rip, tid))| {
                format!(
                    "at {:#x} by thread {tid} ({}) at {}",
                    block * PAGE,
                    crate::landreads::thread_name(tid),
                    crate::landreads::place(rip)
                )
            },
        )
}

// ---------------------------------------------------------------------------
// Counting (stage 1).

/// What the refreshes copied, by why, windows and buffers apart (a pair
/// each): all of it; in parts told written since the copy last took the page;
/// the rest of such told pages (stamped whole); taken for the first time;
/// found written by the asking, nobody told; a landing of ours wrote it
/// lately; copied whole by another rule (memory not watched); of all of it,
/// in pages of the runtime's table; copied on the told path (stage 2); left
/// by the told path where the asking's answer copies whole.
const K_COPIED: usize = 0;
const K_TOLD: usize = 1;
const K_TOLD_PAGE: usize = 2;
const K_FIRST: usize = 3;
const K_WATCH: usize = 4;
const K_LANDING: usize = 5;
const K_FORCED: usize = 6;
const K_TABLE: usize = 7;
const K_TOLD_PATH: usize = 8;
const K_SAVED: usize = 9;
const KINDS: usize = 10;
static COUNTS: [AtomicU64; KINDS * 2] = [const { AtomicU64::new(0) }; KINDS * 2];

/// Other counts since the last line.
const S_TOLD_STORAGE: usize = 0;
const S_TOLD_MAPPER: usize = 1;
const S_TOLD_LONG: usize = 2;
const S_LET_GO: usize = 3;
/// Window refreshes answered told; tried and not (a page not the table's or
/// not settled, bytes coming, too long, only the GPU's); pages answered by
/// part, and whole (the book did not know).
const S_ANSWERED: usize = 4;
const S_NOT_TOLD: usize = 5;
const S_BY_PART: usize = 6;
const S_BY_WHOLE: usize = 7;
/// The checker: refreshes compared, bytes compared, ranges found differing
/// and their bytes.
const S_CHECKED: usize = 8;
const S_CHECKED_BYTES: usize = 9;
const S_MISSED: usize = 10;
const S_MISSED_BYTES: usize = 11;
const SCALAR_COUNT: usize = 12;
static SCALARS: [AtomicU64; SCALAR_COUNT] = [const { AtomicU64::new(0) }; SCALAR_COUNT];

/// Why bytes nobody told of were copied, for the list of copies.
const R_FIRST: u8 = 0;
const R_WATCH: u8 = 1;
const R_LANDING: u8 = 2;
const R_FORCED: u8 = 3;

fn reason(r: u8) -> &'static str {
    match r {
        R_FIRST => "first use",
        R_WATCH => "found written by the asking",
        R_LANDING => "a landing of ours",
        _ => "copied whole (not watched)",
    }
}

/// Bytes copied that nobody told of, by copy (start, bytes) and why; in parts
/// by the copy's address.
#[allow(clippy::type_complexity)]
static UNTOLD: [Mutex<Option<HashMap<(u64, u64, u8), u64>>>; 16] = [const { Mutex::new(None) }; 16];

/// `bytes` by why ([`R_FIRST`]..), under one lock.
fn untold(copy: (u64, u64), bytes: &[u64]) {
    if bytes.iter().all(|&b| b == 0) {
        return;
    }
    let mut map = UNTOLD[(copy.0 >> 22) as usize % UNTOLD.len()].lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    for (why, &n) in bytes.iter().enumerate().filter(|b| *b.1 != 0) {
        *map.entry((copy.0, copy.1, why as u8)).or_insert(0) += n;
    }
}

/// A refresh of copy `copy` (title start, bytes; a window or not) takes
/// `runs` (from, to, whether the copy held it before) after asking `now`;
/// `again`: the pages held before, with the asking each was taken at, in
/// page order. Counted (and the told pages taken noted for [`log`]'s late
/// ones). `told_path`: answered from what was told (stage 2).
pub(crate) fn count(copy: (u64, u64), window: bool, now: u64, runs: &[(usize, usize, bool)], again: &[(usize, u64)], told_path: bool) {
    let mut sum = [0u64; KINDS];
    let mut why = [0u64; 3];
    for &(a, b, known) in runs {
        if a >= b {
            continue;
        }
        let n = (b - a) as u64;
        sum[K_COPIED] += n;
        if told_path {
            sum[K_TOLD_PATH] += n;
        }
        if crate::soft::all(a, b) {
            sum[K_TABLE] += n;
        }
        for page in a / PAGE..=(b - 1) / PAGE {
            let (pa, pb) = (a.max(page * PAGE), b.min((page + 1) * PAGE));
            let seg = (pb - pa) as u64;
            let taken = if known { again.binary_search_by_key(&page, |p| p.0).map_or(0, |i| again[i].1) } else { 0 };
            // (The ledger's lock only where something was told in the last
            // 256 KiB after the copy took the page.)
            let told = if ext_newest(page).load(Relaxed) > taken {
                let mut book = book(page);
                let parts = if known { book.ext_since(page, taken) } else { 0 };
                book.pick(page, now);
                parts
            } else {
                0
            };
            if !known {
                sum[K_FIRST] += seg;
                why[R_FIRST as usize] += seg;
                continue;
            }
            let in_parts = overlap(page, told, pa, pb) as u64;
            if told != 0 {
                sum[K_TOLD] += in_parts;
                sum[K_TOLD_PAGE] += seg - in_parts;
            } else if crate::watch::landed_lately(pa, pb - pa, 2) {
                sum[K_LANDING] += seg;
                why[R_LANDING as usize] += seg;
            } else {
                sum[K_WATCH] += seg;
                why[R_WATCH as usize] += seg;
            }
        }
    }
    add_counts(window, &sum);
    untold(copy, &why);
}

/// A refresh of copy `copy` copied `[from, to)` whole, asking nothing (the
/// memory is not watched).
pub(crate) fn count_forced(copy: (u64, u64), window: bool, from: usize, to: usize) {
    if from >= to {
        return;
    }
    let mut sum = [0u64; KINDS];
    let n = (to - from) as u64;
    sum[K_COPIED] = n;
    sum[K_FORCED] = n;
    if crate::soft::all(from, to) {
        sum[K_TABLE] = n;
    }
    add_counts(window, &sum);
    let mut why = [0u64; 4];
    why[R_FORCED as usize] = n;
    untold(copy, &why);
}

/// Of `again` (pages a refresh of `[from, to)` takes again, as for
/// [`count`]), what the told answer (`told`, parts of each) leaves of what
/// the asking's answer takes (`asked`, the same; `None`: whole pages, as it
/// answers for the table's).
pub(crate) fn saved(window: bool, again: &[(usize, u64)], asked: Option<&[u16]>, told: &[u16], from: usize, to: usize) {
    let mut sum = [0u64; KINDS];
    for (i, (&(page, _), &told)) in again.iter().zip(told).enumerate() {
        let asked = asked.and_then(|a| a.get(i).copied()).unwrap_or(WHOLE);
        sum[K_SAVED] += overlap(page, asked & !told, from, to) as u64;
    }
    add_counts(window, &sum);
}

fn add_counts(window: bool, sum: &[u64; KINDS]) {
    for (k, &n) in sum.iter().enumerate() {
        if n != 0 {
            COUNTS[k * 2 + usize::from(!window)].fetch_add(n, Relaxed);
        }
    }
}

// ---------------------------------------------------------------------------
// The reach of root views (quick-cuts-r8.md, section 3, change 2, stage 1:
// counters only, with `VICTORY_SYNC_TELL_COUNT=1`; nothing copied changes).
//
// A root view is asked for without a length, and its window's refresh takes
// everything from its address to the end of the 4 MiB cell
// (`crate::draw`'s root views, `Shadow::left`). How much of that a draw ever
// reads is not known; known is the highest byte an ask with a length named in
// the window (a view with its size, a draw's vertex or index buffer, indirect
// arguments, a copy's range: `crate::shadow`'s `noted`).

/// Since the last line: of the windows' refreshes, the bytes copied; of those,
/// in windows with a known reach, and of those the bytes above it; in windows
/// without one. The windows refreshed (each once a frame): with a known reach,
/// of those also asked for without a length (root views), without one. Then of
/// the table's pages found written by the asking (taken whole), windows and
/// buffers apart (a pair each): 4 KiB parts taken, of those the parts that
/// differed from the copy in a byte at least (compared before the copy), parts
/// not compared (a copy in card memory the CPU maps, or none to compare).
const RE_COPIED: usize = 0;
const RE_KNOWN: usize = 1;
const RE_ABOVE: usize = 2;
const RE_UNKNOWN: usize = 3;
const RE_WINDOWS_KNOWN: usize = 4;
const RE_WINDOWS_ROOTED: usize = 5;
const RE_WINDOWS_UNKNOWN: usize = 6;
const TP_PARTS: usize = 7;
const TP_DIFFERING: usize = 9;
const TP_NOT_COMPARED: usize = 11;
const REACH_COUNT: usize = 13;
static REACH: [AtomicU64; REACH_COUNT] = [const { AtomicU64::new(0) }; REACH_COUNT];

/// A window's refresh copied `bytes`, `above` of them above its known reach
/// (`known`: an ask with a length named one; else `above` is 0); `rooted`:
/// it was also asked for without a length; `first`: its first refresh counted
/// this frame.
pub(crate) fn reach_counted(bytes: u64, above: u64, known: bool, rooted: bool, first: bool) {
    REACH[RE_COPIED].fetch_add(bytes, Relaxed);
    if known {
        REACH[RE_KNOWN].fetch_add(bytes, Relaxed);
        if above != 0 {
            REACH[RE_ABOVE].fetch_add(above, Relaxed);
        }
    } else {
        REACH[RE_UNKNOWN].fetch_add(bytes, Relaxed);
    }
    if first {
        match (known, rooted) {
            (true, true) => {
                REACH[RE_WINDOWS_KNOWN].fetch_add(1, Relaxed);
                REACH[RE_WINDOWS_ROOTED].fetch_add(1, Relaxed);
            }
            (true, false) => {
                REACH[RE_WINDOWS_KNOWN].fetch_add(1, Relaxed);
            }
            (false, _) => {
                REACH[RE_WINDOWS_UNKNOWN].fetch_add(1, Relaxed);
            }
        }
    }
}

/// A refresh of a window (or of a buffer's copy) took `parts` 4 KiB parts of
/// the runtime's table's pages the asking found written (whole pages), of
/// which `differing` differed from the copy before it took them, and
/// `not_compared` were not compared.
pub(crate) fn table_parts_counted(window: bool, parts: u64, differing: u64, not_compared: u64) {
    let w = usize::from(!window);
    REACH[TP_PARTS + w].fetch_add(parts, Relaxed);
    REACH[TP_DIFFERING + w].fetch_add(differing, Relaxed);
    REACH[TP_NOT_COMPARED + w].fetch_add(not_compared, Relaxed);
}

/// The line of the reach of root views and the table's parts, per frame.
fn reach_line(frames: f64) {
    let r: Vec<f64> = REACH.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "sync by tell, the reach of root views per frame (VICTORY_SYNC_TELL_COUNT=1, counters only): windows refreshed {:.1} with a \
         known reach (an ask with a length named their highest byte read: a view with its size, a draw's vertex or index buffer, \
         indirect arguments; {:.1} of them asked for without a length too) and {:.1} without one (asked for without a length only: root \
         views, reach unknown); window bytes copied {:.2} MB, {:.2} MB of them in windows with a known reach, {:.2} MB of those above \
         it, {:.2} MB in windows with the reach unknown. The runtime's table's pages found written by the asking (taken whole), \
         windows / buffers: {:.0} / {:.0} parts of 4 KiB copied, {:.0} / {:.0} of them differing from the copy in a byte at least, \
         {:.0} / {:.0} not compared (a copy in card memory the CPU maps, or none of its own); the compare before each copy is on with the counters (it costs \
         a read of each part)",
        r[RE_WINDOWS_KNOWN],
        r[RE_WINDOWS_ROOTED],
        r[RE_WINDOWS_UNKNOWN],
        mb(r[RE_COPIED]),
        mb(r[RE_KNOWN]),
        mb(r[RE_ABOVE]),
        mb(r[RE_UNKNOWN]),
        r[TP_PARTS],
        r[TP_PARTS + 1],
        r[TP_DIFFERING],
        r[TP_DIFFERING + 1],
        r[TP_NOT_COMPARED],
        r[TP_NOT_COMPARED + 1],
    );
}

/// Since the last line (`VICTORY_SYNC_TELL_COUNT=1`, counters only), the
/// window bytes the refreshes copied (the "copies by kind" line's windows,
/// `crate::shadow`'s `count_copy`) by how the title memory of the whole
/// window is mapped (`crate::inplace::mapped`): bytes, then refreshes, of
/// private memory (no view: `XMemVirtualAlloc`'s), the page pool (views of
/// runs of pages), views of single 64 KiB pages (the runtime's table,
/// `XMemMapPhysicalPagesScatter`) whose section offsets follow one another
/// (one run of the section), the same scattered, and the rest (views over a
/// part only, or pool and single pages both). Last, of the scattered single
/// pages: bytes of those whose pages up to their known reach (root views:
/// [`reach_counted`]) are one run.
const MP_PRIVATE: usize = 0;
const MP_POOL: usize = 1;
const MP_PAGES_RUN: usize = 2;
const MP_PAGES_SCATTERED: usize = 3;
const MP_OTHER: usize = 4;
const MP_KINDS: usize = 5;
const MP_RUN_TO_REACH: usize = 2 * MP_KINDS;
static MAPPING: [AtomicU64; 2 * MP_KINDS + 1] = [const { AtomicU64::new(0) }; 2 * MP_KINDS + 1];

/// A window's refresh copied `bytes` of title memory mapped as `mapped`
/// says; `to_reach`: how its pages up to its known reach are mapped (asked
/// only of scattered single pages with a reach below the window's end).
pub(crate) fn mapping_counted(bytes: u64, mapped: crate::inplace::Mapped, to_reach: Option<crate::inplace::Mapped>) {
    use crate::inplace::Mapped;
    let kind = match mapped {
        Mapped::Private => MP_PRIVATE,
        Mapped::Pool => MP_POOL,
        Mapped::Pages { run: true } => MP_PAGES_RUN,
        Mapped::Pages { run: false } => MP_PAGES_SCATTERED,
        Mapped::Other => MP_OTHER,
    };
    MAPPING[kind].fetch_add(bytes, Relaxed);
    MAPPING[MP_KINDS + kind].fetch_add(1, Relaxed);
    if to_reach == Some(Mapped::Pages { run: true }) {
        MAPPING[MP_RUN_TO_REACH].fetch_add(bytes, Relaxed);
    }
}

/// The line of [`MAPPING`], per frame.
fn mapping_line(frames: f64) {
    let m: Vec<f64> = MAPPING.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "window bytes copied by mapping per frame (VICTORY_SYNC_TELL_COUNT=1, counters only; the whole window as the views census has \
         it): private memory {:.2} MB in {:.1} refreshes; the page pool (views of runs of pages) {:.2} MB in {:.1}; single 64 KiB pages \
         (the runtime's table, scatter maps), section offsets one run {:.2} MB in {:.1}, scattered {:.2} MB in {:.1} ({:.2} MB of \
         those one run up to their known reach); views over a part only, or pool and single pages both {:.2} MB in {:.1}",
        mb(m[MP_PRIVATE]),
        m[MP_KINDS + MP_PRIVATE],
        mb(m[MP_POOL]),
        m[MP_KINDS + MP_POOL],
        mb(m[MP_PAGES_RUN]),
        m[MP_KINDS + MP_PAGES_RUN],
        mb(m[MP_PAGES_SCATTERED]),
        m[MP_KINDS + MP_PAGES_SCATTERED],
        mb(m[MP_RUN_TO_REACH]),
        mb(m[MP_OTHER]),
        m[MP_KINDS + MP_OTHER],
    );
}

// ---------------------------------------------------------------------------
// The told answer (stage 2) and the checker.

/// The longest range a told answer is made for (pages): a window is 4 MiB.
const ANSWER_MOST: usize = 1 << 10;

/// What was told of a range: the stamps of its pages and, for each, what the
/// book knows of its parts.
pub(crate) struct Answer {
    now: u64,
    /// Page, stamp, [`Book::known`], in page order.
    pages: Vec<(usize, u64, Option<(u64, [u64; PARTS])>)>,
}

/// The told answer for `[start, end)`, if every page of it is the table's and
/// settled and no bytes are coming into one (`crate::soft::settled_stamps`).
/// `None` otherwise: the asking answers as before.
pub(crate) fn answer(start: usize, end: usize) -> Option<Answer> {
    let fits = end > start && end.div_ceil(PAGE) - start / PAGE <= ANSWER_MOST;
    let answer = if fits && !crate::watch::gpu_only(start, end) {
        crate::soft::settled_stamps(start, end, |now, stamps| {
            let mut pages = Vec::new();
            for (page, stamp) in stamps {
                pages.push((page, stamp, book(page).known(page)));
            }
            Answer { now, pages }
        })
    } else {
        None
    };
    SCALARS[if answer.is_some() { S_ANSWERED } else { S_NOT_TOLD }].fetch_add(1, Relaxed);
    answer
}

impl Answer {
    /// The asking's number the answer stands for.
    pub(crate) fn now(&self) -> u64 {
        self.now
    }

    /// The pages changed since tracking began, each with its stamp, in page
    /// order: as `crate::soft::writes` answers.
    pub(crate) fn written(&self) -> Vec<(usize, u64)> {
        self.pages.iter().map(|p| (p.0, p.1)).collect()
    }

    /// Of `again` (page, the asking the copy took it at, in page order: pages
    /// stamped since), the parts to take again, a bit for each 4 KiB.
    pub(crate) fn parts(&self, again: &[(usize, u64)]) -> Vec<u16> {
        let (mut by_part, mut whole) = (0u64, 0u64);
        let out = again
            .iter()
            .map(|&(page, taken)| {
                let parts = match self.pages.binary_search_by_key(&page, |p| p.0) {
                    Ok(i) => told_parts(self.pages[i].1, self.pages[i].2, taken),
                    Err(_) => WHOLE,
                };
                if parts == WHOLE {
                    whole += 1;
                } else {
                    by_part += 1;
                }
                parts
            })
            .collect();
        SCALARS[S_BY_PART].fetch_add(by_part, Relaxed);
        SCALARS[S_BY_WHOLE].fetch_add(whole, Relaxed);
        out
    }
}

/// Ranges the checker found differing, kept for [`log`] (at most
/// [`MISSES_MOST`]): page, the asking of the refresh, copy start.
static MISSES: Mutex<Vec<(usize, u64, u64)>> = Mutex::new(Vec::new());
const MISSES_MOST: usize = 4096;

/// The checker compared `compared` bytes of copy `copy` (start, bytes, id),
/// refreshed after asking `now`, that the told answer would have left; at
/// `missed` (address, bytes) the copy's bytes changed all the same.
pub(crate) fn checked(copy: (u64, u64, u64), now: u64, compared: u64, missed: &[(usize, usize)]) {
    SCALARS[S_CHECKED].fetch_add(1, Relaxed);
    SCALARS[S_CHECKED_BYTES].fetch_add(compared, Relaxed);
    if missed.is_empty() {
        return;
    }
    static SAID: AtomicU64 = AtomicU64::new(0);
    SCALARS[S_MISSED].fetch_add(missed.len() as u64, Relaxed);
    SCALARS[S_MISSED_BYTES].fetch_add(missed.iter().map(|m| m.1 as u64).sum(), Relaxed);
    {
        let mut misses = MISSES.lock().unwrap_or_else(|e| e.into_inner());
        for &(at, _) in missed {
            if misses.len() < MISSES_MOST {
                misses.push((at / PAGE, now, copy.0));
            }
        }
    }
    for &(at, bytes) in missed {
        let said = SAID.fetch_add(1, Relaxed) + 1;
        if said > 64 && !said.is_power_of_two() {
            continue;
        }
        let page = at / PAGE;
        let (who, frame) = book(page).pages.get(&page).map_or((Who::Other, 0), |p| (p.who, p.frame));
        tracing::warn!(
            said,
            copy = copy.2,
            copy_start = format_args!("{:#x}", copy.0),
            copy_bytes = copy.1,
            address = format_args!("{at:#x}"),
            bytes,
            asking = now,
            stamp = ?crate::soft::stamp_of(page),
            last_told_by = who.name(),
            told_in_frame = frame,
            writer = %writer_text(page),
            "sync by tell: bytes the told answer would have left changed all the same (a write not told part by part; \
             VICTORY_SYNC_TELL_CHECK=1)"
        );
    }
}

// ---------------------------------------------------------------------------
// The line.

/// Once in about 5 s (the frame-rate line's `frames` each second).
pub(crate) fn log(frames: f64) {
    if !recording() {
        return;
    }
    static SUM: Mutex<(f64, Option<std::time::Instant>)> = Mutex::new((0.0, None));
    let frames = {
        let mut sum = SUM.lock().unwrap_or_else(|e| e.into_inner());
        sum.0 += frames;
        let began = *sum.1.get_or_insert_with(std::time::Instant::now);
        if began.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        let frames = sum.0.max(1.0);
        *sum = (0.0, Some(std::time::Instant::now()));
        frames
    };
    let k: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let s: Vec<u64> = SCALARS.iter().map(|c| c.swap(0, Relaxed)).collect();
    let mb = |v: f64| v / (1 << 20) as f64;
    // Told pages no refresh took within the frames asked, said once each: in
    // pages a refresh took before, and in pages none ever took (a texture's,
    // memory no copy holds).
    let frame = crate::frame::current();
    let (mut late, mut late_pages, mut never) = (0u64, 0u64, 0u64);
    let (mut pages, mut told_pages) = (0usize, 0usize);
    for shard in &LEDGER {
        let mut book = shard.lock().unwrap_or_else(|e| e.into_inner());
        pages += book.pages.len();
        told_pages += book.pages.values().filter(|p| p.ext.iter().any(|&g| g != 0)).count();
        book.late(frame, mode().late, |_, bytes, picked| {
            if picked {
                late += bytes as u64;
                late_pages += 1;
            } else {
                never += bytes as u64;
            }
        });
    }
    // The copies that took the most nobody told of.
    let mut by: Vec<((u64, u64, u8), u64)> = Vec::new();
    for part in &UNTOLD {
        if let Some(map) = part.lock().unwrap_or_else(|e| e.into_inner()).take() {
            by.extend(map);
        }
    }
    by.sort_unstable_by_key(|b| std::cmp::Reverse(b.1));
    let top: Vec<String> = by
        .iter()
        .take(5)
        .map(|&((start, len, why), bytes)| {
            format!(
                "{start:#x}+{len:#x} {:.2} MB ({}; {})",
                mb(bytes as f64 / frames),
                reason(why),
                writer_text(start as usize / PAGE)
            )
        })
        .collect();
    // The checker's misses: told since (a write under way as the refresh
    // looked) or not.
    let (mut told_after, mut not_told) = (0usize, 0usize);
    for (page, now, _) in std::mem::take(&mut *MISSES.lock().unwrap_or_else(|e| e.into_inner())) {
        if book(page).pages.get(&page).is_some_and(|p| p.any.iter().any(|&g| g > now)) {
            told_after += 1;
        } else {
            not_told += 1;
        }
    }
    tracing::info!(
        "sync by tell, per frame (windows / buffers, MB): copied {:.1} / {:.1}; in parts told written since the copy took them \
         {:.2} / {:.2}, the rest of such told pages {:.2} / {:.2}; nobody told: first use {:.2} / {:.2}, found written by the asking \
         {:.2} / {:.2}, a landing of ours {:.2} / {:.2}, copied whole (not watched) {:.2} / {:.2}; in the runtime's table's pages \
         {:.1} / {:.1}. Told: DirectStorage {:.1} MB, the mapper {:.1} MB, {} too long to note; told pages no refresh took within {} \
         frames: {:.2} MB in {} pages a refresh took before, {:.2} MB in pages none took; the book {} pages ({} told), {} parts let \
         go. Told refreshes (VICTORY_SYNC_TELL {}): {:.0} answered told and {:.0} not (a page not the table's or not settled, bytes \
         coming, too long), {:.0} pages by part and {:.0} whole; copied on the told path {:.2} / {:.2}, left by it {:.2} / {:.2}. \
         Checker (VICTORY_SYNC_TELL_CHECK {}): {:.0} refreshes, {:.2} MB compared, {} ranges differing ({:.1} KB), of the pages \
         {told_after} stamped after, {not_told} not. Most copied that nobody told of: {}",
        mb(k[K_COPIED * 2]),
        mb(k[K_COPIED * 2 + 1]),
        mb(k[K_TOLD * 2]),
        mb(k[K_TOLD * 2 + 1]),
        mb(k[K_TOLD_PAGE * 2]),
        mb(k[K_TOLD_PAGE * 2 + 1]),
        mb(k[K_FIRST * 2]),
        mb(k[K_FIRST * 2 + 1]),
        mb(k[K_WATCH * 2]),
        mb(k[K_WATCH * 2 + 1]),
        mb(k[K_LANDING * 2]),
        mb(k[K_LANDING * 2 + 1]),
        mb(k[K_FORCED * 2]),
        mb(k[K_FORCED * 2 + 1]),
        mb(k[K_TABLE * 2]),
        mb(k[K_TABLE * 2 + 1]),
        mb(s[S_TOLD_STORAGE] as f64 / frames),
        mb(s[S_TOLD_MAPPER] as f64 / frames),
        s[S_TOLD_LONG],
        mode().late,
        mb(late as f64 / frames),
        late_pages,
        mb(never as f64 / frames),
        pages,
        told_pages,
        s[S_LET_GO],
        if telling() { "on now" } else { "off now" },
        s[S_ANSWERED] as f64 / frames,
        s[S_NOT_TOLD] as f64 / frames,
        s[S_BY_PART] as f64 / frames,
        s[S_BY_WHOLE] as f64 / frames,
        mb(k[K_TOLD_PATH * 2]),
        mb(k[K_TOLD_PATH * 2 + 1]),
        mb(k[K_SAVED * 2]),
        mb(k[K_SAVED * 2 + 1]),
        if checking() { "on" } else { "off" },
        s[S_CHECKED] as f64 / frames,
        mb(s[S_CHECKED_BYTES] as f64 / frames),
        s[S_MISSED],
        s[S_MISSED_BYTES] as f64 / 1024.0,
        if top.is_empty() { "none".to_string() } else { top.join("; ") },
    );
    if counting() {
        reach_line(frames);
        mapping_line(frames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: usize = 0x1000;

    #[test]
    fn a_range_is_split_into_pages_and_their_parts() {
        // Within one page.
        assert_eq!(parts_of(P, P * PAGE, P * PAGE + PART), 0b1);
        assert_eq!(parts_of(P, P * PAGE + 1, P * PAGE + 2), 0b1);
        assert_eq!(parts_of(P, P * PAGE + PART - 1, P * PAGE + PART + 1), 0b11);
        assert_eq!(parts_of(P, P * PAGE + 15 * PART, (P + 1) * PAGE), 1 << 15);
        // The whole page, and more on both sides.
        assert_eq!(parts_of(P, P * PAGE, (P + 1) * PAGE), WHOLE);
        assert_eq!(parts_of(P, (P - 1) * PAGE, (P + 2) * PAGE), WHOLE);
        // Across a page's end: each page its own parts.
        let (at, end) = ((P + 1) * PAGE - 2 * PART, (P + 1) * PAGE + PART + 7);
        assert_eq!(parts_of(P, at, end), 0b11 << 14);
        assert_eq!(parts_of(P + 1, at, end), 0b11);
        // Nothing of it.
        assert_eq!(parts_of(P, (P + 1) * PAGE, (P + 2) * PAGE), 0);
        assert_eq!(parts_of(P, P * PAGE + 5, P * PAGE + 5), 0);
    }

    #[test]
    fn told_parts_merge_by_their_newest_number() {
        let mut book = Book::new();
        book.note(P, 0b0110, 10, true, None);
        book.note(P, 0b0011, 7, true, None);
        book.note(P, 0b1000, 12, true, None);
        let p = &book.pages[&P];
        assert_eq!(&p.any[..4], &[7, 10, 10, 12]);
        // The first stamp noted, not the lowest number.
        assert_eq!(p.any_born, 10);
        assert_eq!(since(&p.any, 9), 0b1110);
        assert_eq!(since(&p.any, 10), 0b1000);
        assert_eq!(since(&p.any, 12), 0);
        // Told and stamped apart.
        assert_eq!(book.ext_since(P, 0), 0);
        book.note(P, 0b1, 13, false, Some((Who::Storage, 5)));
        assert_eq!(book.ext_since(P, 12), 0b1);
        assert_eq!(since(&book.pages[&P].any, 12), 0);
        // A range over two pages, noted page by page.
        let mut book = Book::new();
        book.note_range(P * PAGE + 15 * PART, 2 * PART, 20, true, Some((Who::Storage, 1)));
        assert_eq!(book.ext_since(P, 0), 1 << 15);
        assert_eq!(book.ext_since(P + 1, 0), 1);
        assert_eq!(book.pages.len(), 2);
    }

    #[test]
    fn what_the_book_does_not_know_part_by_part_is_taken_whole() {
        let mut book = Book::new();
        // Stamped whole at 5 (mapped), then two parts at 9.
        book.note(P, WHOLE, 5, true, None);
        book.note(P, 0b101, 9, true, None);
        let known = book.known(P);
        // Taken at 6: only the parts written since.
        assert_eq!(told_parts(9, known, 6), 0b101);
        // Taken before the first stamp the book noted: whole.
        assert_eq!(told_parts(9, known, 4), WHOLE);
        // A stamp newer than the book knows: whole.
        assert_eq!(told_parts(11, known, 9), WHOLE);
        // Nothing known of the page: whole.
        assert_eq!(told_parts(9, None, 6), WHOLE);
        // The page left the table: whole until stamped again, and from then
        // on only what is stamped after that.
        book.forget_any(P);
        assert_eq!(book.known(P), None);
        book.note(P, 0b10, 14, true, None);
        let known = book.known(P);
        assert_eq!(told_parts(14, known, 12), WHOLE);
        assert_eq!(told_parts(15, known, 14), WHOLE);
        book.note(P, 0b100, 15, true, None);
        assert_eq!(told_parts(15, book.known(P), 14), 0b100);
    }

    #[test]
    fn told_parts_are_cut_to_the_window() {
        // Parts 1 and 2 of the page, a window from the middle of part 1 to
        // the middle of part 3.
        let (from, to) = (P * PAGE + PART + PART / 2, P * PAGE + 3 * PART + PART / 2);
        assert_eq!(overlap(P, 0b0110, from, to), PART / 2 + PART);
        assert_eq!(overlap(P, WHOLE, from, to), to - from);
        assert_eq!(overlap(P, 0b1, from, to), 0);
        assert_eq!(overlap(P, 0, P * PAGE, (P + 1) * PAGE), 0);
        assert_eq!(overlap(P, WHOLE, P * PAGE, (P + 1) * PAGE), PAGE);
    }

    #[test]
    fn told_pages_no_refresh_took_are_said_once() {
        let mut book = Book::new();
        book.note(P, 0b11, 10, false, Some((Who::Storage, 100)));
        book.note(P + 1, 0b1, 11, false, Some((Who::Mapper, 100)));
        book.note(P + 2, WHOLE, 12, true, None);
        let said = |book: &mut Book, frame: u64| {
            let mut said = Vec::new();
            book.late(frame, 8, |page, bytes, picked| said.push((page, bytes, picked)));
            said
        };
        // Not late yet.
        assert_eq!(said(&mut book, 107), vec![]);
        // P + 1 taken after its write; P before it.
        book.pick(P + 1, 11);
        book.pick(P, 9);
        assert_eq!(said(&mut book, 108), vec![(P, 2 * PART, true)]);
        // Said once.
        assert_eq!(said(&mut book, 200), vec![]);
        // Told again: said again if not taken.
        book.note(P, 0b100, 20, false, Some((Who::Storage, 300)));
        assert_eq!(said(&mut book, 308), vec![(P, 3 * PART, true)]);
        book.note(P, 0b100, 21, false, Some((Who::Storage, 400)));
        book.pick(P, 21);
        assert_eq!(said(&mut book, 500), vec![]);
        // Never taken by any refresh.
        let mut book = Book::new();
        book.note(P, 0b1, 3, false, Some((Who::Storage, 0)));
        assert_eq!(said(&mut book, 8), vec![(P, PART, false)]);
    }
}
