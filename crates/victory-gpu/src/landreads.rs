//! Whether the title's CPU reads what landings put into title memory
//! (`VICTORY_LAND_READS`; off by default), and the read guard of title memory
//! the card owns (`crate::cardowns`): the first stage of "shader-written
//! ranges belong to the card" (`D:\victory-runs\research\cpu-missing-fable.md`,
//! change 1). Counting only: with the switch the copies, the landings and
//! what reaches the card are as without it.
//!
//! What a landing puts into title memory (`crate::land`) is meant for the
//! title's CPU. Whether it reads it is not known: the kernel's write watch
//! tells writes, nothing tells reads. Here a sample of the 4 KiB pages a
//! landing put a new byte into gets the guard flag (`PAGE_GUARD`), which
//! raises a fault at the first access of any kind and is then gone by
//! itself. The fault handler (`crate::watch`) gives such faults to
//! [`fault`] before anything else: it says who touched the page, and the
//! access is made again, now without the guard. Who:
//!
//! - the refresh of a host copy (`Shadow::take`, marked [`Who::Refresh`]):
//!   the landing echo; the guard is set again when the refresh is done, so
//!   that a read of the title's after it is still seen;
//! - the next landing over the page ([`Who::Landing`]): the sample ends
//!   there, its bytes read by nobody, or by refreshes only;
//! - code in our executable ([`Who::Ours`]); in the title's image
//!   ([`Who::Title`]); in another module ([`Who::Library`], a copy routine of
//!   a runtime library: who called it, if the return address on the stack
//!   says so, else counted as the title's);
//! - a write first: the title wrote over the landed bytes.
//!
//! The samples: of the pages with a new byte, one in `VICTORY_LAND_READS_EVERY`
//! (8) by address and frame, at most `VICTORY_LAND_READS` pages (32 with
//! `=1`) per copy and frame. Only memory the kernel's write watch covers (the
//! guards of view memory are left to `crate::watch`), only plain read-write
//! pages, and only with copies of our own (`crate::safecopy`): a read of ours
//! through the kernel would fail on a guarded page instead of faulting. A
//! sample still guarded after some 20 s is let go.
//!
//! Every 5 s: per copy, bytes fetched and landed a frame, the echo, and of
//! the sampled pages those read by the title's CPU (and how many different
//! pages), those read by the next refresh only, and those landed over
//! unread; the bytes so read, estimated from the samples' share.
//!
//! What it costs with the switch: a protection change per sample (some 30
//! a copy and frame at most) and one again after each refresh that reads
//! one, a fault for each first touch. A kernel read of a guarded page (a
//! file write out of it) would fail: none is known for this memory.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

const PAGE: usize = 4096;
/// Pages sampled per copy and frame with `VICTORY_LAND_READS=1`.
const DEFAULT_PAGES: u32 = 32;
/// Room for touches between two frames (more are counted as lost).
const EVENTS: usize = 4096;
/// A sample still guarded this many frames after its landing is let go.
const EXPIRE_FRAMES: u64 = 600;
/// Pages of a guarded range guarded again a frame at most after a touch.
const REARM_MOST: usize = 512;
/// Every so many frames the guarded ranges are looked through for pages
/// that have no guard (committed later, or let go by a change).
const RESCAN_FRAMES: u64 = 150;

/// `VICTORY_LAND_READS`: absent, `0` or not a number: off; `1`: on, with
/// [`DEFAULT_PAGES`] pages a copy and frame; `n` (2-4096): with `n`.
pub(crate) fn parse_switch(value: Option<&str>) -> Option<u32> {
    match value?.trim().parse::<u32>() {
        Ok(0) | Err(_) => None,
        Ok(1) => Some(DEFAULT_PAGES),
        Ok(n) => Some(n.min(4096)),
    }
}

fn pages_asked() -> Option<u32> {
    static PAGES: OnceLock<Option<u32>> = OnceLock::new();
    // (`VICTORY_CARD_CLASS=audit` or `1` asks for it too, as `=1` unless
    // the switch says more.)
    *PAGES.get_or_init(|| {
        parse_switch(std::env::var("VICTORY_LAND_READS").ok().as_deref())
            .or_else(|| crate::cardclass::audits().then_some(DEFAULT_PAGES))
    })
}

/// See the file.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let Some(pages) = pages_asked() else {
            return false;
        };
        let on = crate::safecopy::on();
        let _ = own_image();
        tracing::info!(
            "landed bytes and the title's reads of them (VICTORY_LAND_READS): {}",
            if on {
                format!("{pages} pages a copy and frame at most, one in {} landed pages sampled", every())
            } else {
                "off, the copies of our own are off (VICTORY_SAFE_COPY=0)".to_string()
            }
        );
        on
    })
}

/// One in so many landed pages is a sample (`VICTORY_LAND_READS_EVERY`, 8).
fn every() -> u64 {
    static EVERY: OnceLock<u64> = OnceLock::new();
    *EVERY.get_or_init(|| std::env::var("VICTORY_LAND_READS_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8u64).max(1))
}

/// Whether a page has our guard, or had one lately: the fault handler and
/// the marks look no further without it.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Who touched a guarded page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum Who {
    /// The refresh of a host copy.
    Refresh = 1,
    /// A landing.
    Landing = 2,
    /// Code of our executable.
    Ours = 3,
    /// Code of the title's image.
    Title = 4,
    /// Code of another module, called by neither as far as can be told.
    Library = 5,
    /// The kernel, about to write or read title memory for the title
    /// (`crate::cardall::kernel_access`): never seen by a guard, which it
    /// takes off without a fault, its own access failing.
    Kernel = 6,
    /// The title's own `memcpy` or `memmove`, bound to ours
    /// (`crate::port_descriptors`, renderer port 2): a read of the title's,
    /// placed at the title's call of it (its return address).
    TitleCopy = 7,
}

impl Who {
    pub(crate) fn from_u8(v: u8) -> Option<Who> {
        Some(match v {
            1 => Who::Refresh,
            2 => Who::Landing,
            3 => Who::Ours,
            4 => Who::Title,
            5 => Who::Library,
            6 => Who::Kernel,
            7 => Who::TitleCopy,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Who::Refresh => "a refresh of ours",
            Who::Landing => "a landing of ours",
            Who::Ours => "our code",
            Who::Title => "the title's code",
            Who::Library => "a library's code",
            Who::Kernel => "the kernel, for the title (a file, DirectStorage, a socket)",
            Who::TitleCopy => "the title's memcpy or memmove (ours, renderer port 2), at the title's call of it",
        }
    }

    /// Whether the title made the access (its code, a library's routine it
    /// called, its copy bound to ours).
    pub(crate) fn titles(self) -> bool {
        matches!(self, Who::Title | Who::Library | Who::TitleCopy)
    }
}

thread_local! {
    /// What this thread is doing, if it is one of [`Who::Refresh`] or
    /// [`Who::Landing`] (0: nothing marked).
    static MARK: Cell<u8> = const { Cell::new(0) };
    /// Pages whose guard a marked refresh on this thread took off, to be
    /// guarded again when it is done ([`Mark`]). The fault handler adds to it
    /// only within its room (no allocation there).
    static REARM: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// While it lives, faults of this thread on guarded pages are counted as
/// `who`'s; when the outermost ends, pages a refresh took the guard off are
/// guarded again.
pub(crate) struct Mark {
    was: u8,
    live: bool,
}

/// See [`Mark`]. Nothing is done unless a page has our guard.
pub(crate) fn mark(who: Who) -> Mark {
    if !ACTIVE.load(Relaxed) {
        return Mark { was: 0, live: false };
    }
    if who == Who::Refresh {
        REARM.with(|r| {
            if let Ok(mut v) = r.try_borrow_mut()
                && v.capacity() < 64
            {
                v.reserve(64);
            }
        });
    }
    let was = MARK.with(|m| m.replace(who as u8));
    Mark { was, live: true }
}

impl Drop for Mark {
    fn drop(&mut self) {
        if !self.live {
            return;
        }
        MARK.with(|m| m.set(self.was));
        if self.was != 0 {
            return;
        }
        let pages: Vec<usize> = REARM.with(|r| match r.try_borrow_mut() {
            Ok(mut v) if !v.is_empty() => v.drain(..).collect(),
            _ => Vec::new(),
        });
        if !pages.is_empty() {
            guard_again(&pages);
        }
    }
}

/// The title's main image: its first address and its end.
static TITLE_IMAGE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// The title's main image is mapped at `base`.
pub(crate) fn title_image(base: usize) {
    // SAFETY: a mapped PE image (the loader's).
    let end = base + unsafe { image_size(base) };
    TITLE_IMAGE[1].store(end, Relaxed);
    TITLE_IMAGE[0].store(base, Relaxed);
}

/// `at` as an offset in the title's main image, if it lies there.
pub(crate) fn title_offset(at: usize) -> Option<usize> {
    let base = TITLE_IMAGE[0].load(Relaxed);
    (base != 0 && (base..TITLE_IMAGE[1].load(Relaxed)).contains(&at)).then(|| at - base)
}

/// `SizeOfImage` of the PE image at `base`.
///
/// # Safety
/// `base` is a mapped PE image.
unsafe fn image_size(base: usize) -> usize {
    // SAFETY: the DOS header's offset of the NT headers, and the optional
    // header's `SizeOfImage` (0x50 into them), of a mapped image.
    unsafe {
        let nt = base + (base as *const u8).add(0x3c).cast::<u32>().read_unaligned() as usize;
        (nt as *const u8).add(0x50).cast::<u32>().read_unaligned() as usize
    }
}

/// Our executable: its first address and its end.
fn own_image() -> (usize, usize) {
    static OWN: OnceLock<(usize, usize)> = OnceLock::new();
    *OWN.get_or_init(|| {
        // SAFETY: the process's own image, mapped as long as the process.
        let base = unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) } as usize;
        if base == 0 {
            return (0, 0);
        }
        // SAFETY: as above.
        (base, base + unsafe { image_size(base) })
    })
}

/// Who an access from instruction `rip`, stack at `rsp`, of this thread is,
/// and where: the instruction, or for a routine of a library what called it
/// (the return address on top of the stack), if that is known.
fn classify(rip: usize, rsp: usize) -> (Who, usize) {
    match MARK.with(Cell::get) {
        1 => return (Who::Refresh, rip),
        2 => return (Who::Landing, rip),
        _ => {}
    }
    let of = |pc: usize| -> Option<Who> {
        let (a, b) = own_image();
        if (a..b).contains(&pc) {
            // The title's `memcpy` and `memmove` bound to ours
            // (`crate::port_descriptors::import`): its own copy.
            if crate::port_descriptors::wraps(pc) {
                return Some(Who::TitleCopy);
            }
            return Some(Who::Ours);
        }
        let (a, b) = (TITLE_IMAGE[0].load(Relaxed), TITLE_IMAGE[1].load(Relaxed));
        (a != 0 && (a..b).contains(&pc)).then_some(Who::Title)
    };
    if let Some(who) = of(rip) {
        // The title's copy bound to ours: where the title called it (the
        // first return address in the title's image above the instruction;
        // the copy has unwind data of ours).
        if who == Who::TitleCopy {
            let title = (TITLE_IMAGE[0].load(Relaxed), TITLE_IMAGE[1].load(Relaxed));
            let caller = chain(rip).into_iter().find(|&f| title.0 != 0 && (title.0..title.1).contains(&f));
            return (who, caller.unwrap_or(rip));
        }
        return (who, rip);
    }
    // A routine of a library (a copy): what called it, if the return address
    // is at the top of the stack still (a leaf routine's).
    if rsp != 0 && rsp.is_multiple_of(8) {
        // SAFETY: the faulting thread's stack pointer, on this thread: the
        // stack the handler runs on lies below it.
        let caller = unsafe { (rsp as *const usize).read_volatile() };
        if let Some(who) = of(caller) {
            return (who, caller);
        }
    }
    (Who::Library, rip)
}

/// Title ranges (from, to) any page of which got a guard of ours, ever: a
/// guard fault there is ours whatever the records say (a guard set again
/// after its record went, a fault that waited for the lock while the record
/// changed), and is never passed on. Only added to, and read without a lock
/// by the fault handler: the entries up to [`DOMAIN_LEN`] are written before
/// it grows.
const DOMAIN_MOST: usize = 2048;
static DOMAIN: [(AtomicUsize, AtomicUsize); DOMAIN_MOST] = [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; DOMAIN_MOST];
static DOMAIN_LEN: AtomicUsize = AtomicUsize::new(0);
static DOMAIN_ADD: Mutex<()> = Mutex::new(());
/// Guard faults no record took, claimed by [`DOMAIN`] (since the last line).
static STRAYS: AtomicUsize = AtomicUsize::new(0);

/// Whether `page` lies in a range of [`DOMAIN`]. No lock, no allocation.
fn in_domain(page: usize) -> bool {
    let n = DOMAIN_LEN.load(std::sync::atomic::Ordering::Acquire);
    DOMAIN[..n].iter().any(|(a, b)| a.load(Relaxed) <= page && page < b.load(Relaxed))
}

/// `[from, to)` is to get guards of ours: into [`DOMAIN`] first. False if
/// there is no room (then no guard goes there).
fn domain_add(from: usize, to: usize) -> bool {
    let n = DOMAIN_LEN.load(std::sync::atomic::Ordering::Acquire);
    if DOMAIN[..n].iter().any(|(a, b)| a.load(Relaxed) <= from && to <= b.load(Relaxed)) {
        return true;
    }
    let _adding = DOMAIN_ADD.lock().unwrap_or_else(|e| e.into_inner());
    let n = DOMAIN_LEN.load(std::sync::atomic::Ordering::Acquire);
    if DOMAIN[..n].iter().any(|(a, b)| a.load(Relaxed) <= from && to <= b.load(Relaxed)) {
        return true;
    }
    if n == DOMAIN_MOST {
        return false;
    }
    DOMAIN[n].0.store(from, Relaxed);
    DOMAIN[n].1.store(to, Relaxed);
    DOMAIN_LEN.store(n + 1, std::sync::atomic::Ordering::Release);
    true
}

/// Where instruction `rip` is, for the log: `title+0x..`, `victory+0x..`, a
/// module's name and offset, or the address.
pub(crate) fn place(rip: usize) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    let title = TITLE_IMAGE[0].load(Relaxed);
    if title != 0 && (title..TITLE_IMAGE[1].load(Relaxed)).contains(&rip) {
        return format!("title+{:#x}", rip - title);
    }
    let (own, end) = own_image();
    if (own..end).contains(&rip) {
        return format!("victory+{:#x}", rip - own);
    }
    let mut module = std::ptr::null_mut();
    // SAFETY: an address asked about; the handle is not counted.
    let found = unsafe {
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, rip as *const u16, &mut module)
    } != 0;
    if !found || module.is_null() {
        return format!("{rip:#x}");
    }
    let mut name = [0u16; 260];
    // SAFETY: a module handle and our buffer with its length.
    let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&name[..n.min(name.len())]);
    let file = path.rsplit(['\\', '/']).next().unwrap_or(&path);
    format!("{file}+{:#x}", rip - module as usize)
}

/// The name a thread was given, if it is still there and has one.
pub(crate) fn thread_name(tid: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: a plain open of a thread by its number.
    let thread = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
    if thread.is_null() {
        return "gone".into();
    }
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: an open handle; the system allocates the text.
    let asked = unsafe { GetThreadDescription(thread, &mut text) };
    let mut name = String::new();
    if asked >= 0 && !text.is_null() {
        let mut n = 0;
        // SAFETY: a terminated text of the system's.
        while n < 256 && unsafe { *text.add(n) } != 0 {
            n += 1;
        }
        // SAFETY: as above, `n` units.
        name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, n) });
        // SAFETY: the system's allocation, given back once.
        unsafe { LocalFree(text.cast()) };
    }
    // SAFETY: the handle opened above.
    unsafe { CloseHandle(thread) };
    if name.is_empty() { "no name".into() } else { name }
}

/// A touch of a guarded page, for the lines and for `crate::cardowns`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Event {
    pub(crate) page: usize,
    /// The sample's copy; 0 for a page of a guarded range.
    pub(crate) copy: u64,
    pub(crate) who: Who,
    pub(crate) write: bool,
    pub(crate) tid: u32,
    pub(crate) rip: usize,
    /// For code of ours: the return addresses above the faulting routine
    /// ([`chain`]); zeros for the rest.
    pub(crate) chain: [usize; CHAIN],
}

/// Return addresses kept per touch by code of ours.
const CHAIN: usize = 4;

/// The return addresses above instruction `rip` on this thread's stack, as
/// the system's unwinder finds them from the fault handler: who called the
/// copy routine that faulted, and who called that. No allocation.
fn chain(rip: usize) -> [usize; CHAIN] {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    let mut frames = [std::ptr::null_mut(); 48];
    // SAFETY: room for as many frames as asked.
    let n = unsafe { RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
    let frames = &frames[..n.min(frames.len())];
    let mut out = [0; CHAIN];
    // (The handler's own frames and the dispatcher's come first, then the
    // faulting instruction.)
    if let Some(at) = frames.iter().position(|&f| f as usize == rip) {
        for (o, &f) in out.iter_mut().zip(&frames[at + 1..]) {
            *o = f as usize;
        }
    }
    out
}

/// A sampled page.
#[derive(Clone, Copy, Debug)]
struct Sample {
    copy: u64,
    /// Bytes the landing put into the page.
    bytes: u32,
    /// The frame of its landing.
    frame: u64,
    /// Whether its guard is set (or about to be).
    armed: bool,
    /// Whether a refresh of ours read it.
    echoed: bool,
    /// Whether it is over (taken out at the next frame).
    done: bool,
}

/// How a sample ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Read,
    Wrote,
    Ours,
    /// Landed over, read by refreshes only (or by nobody).
    Landed,
    /// Let go (too long guarded, or the memory changed).
    Gone,
}

/// Per copy, since the last line (its place stays).
#[derive(Default, Clone, Debug)]
struct Tally {
    start: u64,
    len: u64,
    fetched: u64,
    landed: u64,
    echo: u64,
    armed: u64,
    echo_reads: u64,
    read: u64,
    read_bytes: u64,
    echo_only: u64,
    echo_only_bytes: u64,
    unread: u64,
    unread_bytes: u64,
    wrote: u64,
    wrote_bytes: u64,
    ours: u64,
    ours_bytes: u64,
    gone: u64,
    gone_bytes: u64,
    /// Different pages the title's CPU read.
    pages: BTreeSet<usize>,
    /// The frame and the samples taken in it.
    budget: (u64, u32),
}

impl Tally {
    /// Bytes landed a frame that the title's CPU read, and that refreshes
    /// alone read before they were landed over: the samples' shares of the
    /// landed bytes.
    fn estimates(&self) -> (f64, f64) {
        let ended = self.read_bytes + self.echo_only_bytes + self.unread_bytes + self.wrote_bytes + self.ours_bytes;
        if ended == 0 {
            return (0.0, 0.0);
        }
        let share = |b: u64| self.landed as f64 * b as f64 / ended as f64;
        (share(self.read_bytes), share(self.echo_only_bytes))
    }
}

/// A title range whose pages are all guarded (`crate::cardowns`).
#[derive(Debug)]
struct Guarded {
    from: usize,
    to: usize,
    /// A bit per page: its guard is set (or about to be).
    bits: Vec<u64>,
    /// Pages whose guard a touch took off, to be guarded again; room for
    /// every page (the fault handler does not allocate).
    fired: Vec<usize>,
}

impl Guarded {
    fn new(from: usize, to: usize) -> Guarded {
        let pages = (to - from) / PAGE;
        Guarded { from, to, bits: vec![0; pages.div_ceil(64)], fired: Vec::with_capacity(pages) }
    }

    fn bit(&self, page: usize) -> bool {
        let i = (page - self.from) / PAGE;
        self.bits[i / 64] >> (i % 64) & 1 != 0
    }

    fn set(&mut self, page: usize, on: bool) {
        let i = (page - self.from) / PAGE;
        if on {
            self.bits[i / 64] |= 1 << (i % 64);
        } else {
            self.bits[i / 64] &= !(1 << (i % 64));
        }
    }

    fn armed(&self) -> usize {
        self.bits.iter().map(|b| b.count_ones() as usize).sum()
    }
}

/// What the fault handler is to do after [`Book::touched`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Touch {
    /// Not a page of ours: the fault goes on to the others.
    NotOurs,
    /// Ours, and done with.
    Done,
    /// Ours: to be guarded again when the refresh is done.
    Again,
}

/// Everything, under one lock.
struct Book {
    samples: BTreeMap<usize, Sample>,
    tallies: HashMap<u64, Tally>,
    guarded: Vec<Guarded>,
    /// Touches since the last frame; within their room.
    events: Vec<Event>,
    /// Counts since the last line: touches without room, samples refused
    /// (not plain read-write, or the guards' memory), pages not guarded
    /// again for want of room, faults taken.
    lost: u64,
    refused: u64,
    rearm_lost: u64,
    faults: u64,
    /// Faults on guarded ranges since [`guarded_stats`] last asked.
    range_faults: u64,
    /// Since the last line, the samples' first touches by code of ours and
    /// reads by the title's, by where (who, instruction or caller): times.
    sites: HashMap<(Who, usize, [usize; CHAIN]), u64>,
    /// The chain of the touch being counted ([`counted`] for [`Book::touched`]).
    chain: [usize; CHAIN],
}

impl Book {
    fn new() -> Book {
        Book {
            samples: BTreeMap::new(),
            tallies: HashMap::new(),
            guarded: Vec::new(),
            events: Vec::with_capacity(EVENTS),
            lost: 0,
            refused: 0,
            rearm_lost: 0,
            faults: 0,
            range_faults: 0,
            sites: HashMap::new(),
            chain: [0; CHAIN],
        }
    }

    fn tally(&mut self, copy: u64, start: u64, len: u64) -> &mut Tally {
        self.tallies.entry(copy).or_insert_with(|| Tally { start, len, ..Tally::default() })
    }

    /// Whether `page`, landed in `copy` in `frame`, is to be a sample: one
    /// in `every` by address and frame, at most `most` a copy and frame.
    #[allow(clippy::too_many_arguments)]
    fn wanted(&mut self, copy: u64, start: u64, len: u64, frame: u64, page: usize, most: u32, every: u64) -> bool {
        if !sampled(page, frame, every) {
            return false;
        }
        let tally = self.tally(copy, start, len);
        if tally.budget.0 != frame {
            tally.budget = (frame, 0);
        }
        if tally.budget.1 >= most {
            return false;
        }
        tally.budget.1 += 1;
        true
    }

    /// `page` is a sample of `copy` from here on, its guard about to be set.
    fn arm(&mut self, copy: u64, page: usize, bytes: u32, frame: u64) {
        self.samples.insert(page, Sample { copy, bytes, frame, armed: true, echoed: false, done: false });
        if let Some(t) = self.tallies.get_mut(&copy) {
            t.armed += 1;
        }
    }

    /// The guard of a sample could not be set.
    fn refused(&mut self, page: usize) {
        if let Some(s) = self.samples.remove(&page)
            && let Some(t) = self.tallies.get_mut(&s.copy)
        {
            t.armed = t.armed.saturating_sub(1);
        }
        self.refused += 1;
    }

    fn end(&mut self, page: usize, how: End) {
        let Some(s) = self.samples.get_mut(&page) else {
            return;
        };
        if s.done {
            return;
        }
        s.done = true;
        s.armed = false;
        let (copy, bytes, echoed) = (s.copy, u64::from(s.bytes), s.echoed);
        let Some(t) = self.tallies.get_mut(&copy) else {
            return;
        };
        match how {
            End::Read => {
                t.read += 1;
                t.read_bytes += bytes;
            }
            End::Wrote => {
                t.wrote += 1;
                t.wrote_bytes += bytes;
            }
            End::Ours => {
                t.ours += 1;
                t.ours_bytes += bytes;
            }
            End::Landed if echoed => {
                t.echo_only += 1;
                t.echo_only_bytes += bytes;
            }
            End::Landed => {
                t.unread += 1;
                t.unread_bytes += bytes;
            }
            End::Gone => {
                t.gone += 1;
                t.gone_bytes += bytes;
            }
        }
    }

    /// A landing puts new bytes into `page` again: a sample there ends.
    fn landed_over(&mut self, page: usize) {
        self.end(page, End::Landed);
    }

    /// The fault handler's part: `page` was touched by `who` (a write or a
    /// read). No allocation here.
    fn touched(&mut self, page: usize, who: Who, write: bool, tid: u32, rip: usize) -> Touch {
        let chain = std::mem::take(&mut self.chain);
        let event = |copy: u64| Event { page, copy, who, write, tid, rip, chain };
        if let Some(s) = self.samples.get_mut(&page) {
            if !s.armed {
                return Touch::NotOurs;
            }
            self.faults += 1;
            s.armed = false;
            let copy = s.copy;
            match (who, write) {
                (Who::Refresh, false) => {
                    s.echoed = true;
                    if let Some(t) = self.tallies.get_mut(&copy) {
                        t.echo_reads += 1;
                    }
                    return Touch::Again;
                }
                (Who::Refresh | Who::Landing, _) => self.end(page, End::Landed),
                (Who::Ours, _) => self.end(page, End::Ours),
                (_, true) => self.end(page, End::Wrote),
                (_, false) => self.end(page, End::Read),
            }
            self.note(event(copy));
            return Touch::Done;
        }
        let Some(g) = self.guarded.iter_mut().find(|g| g.from <= page && page < g.to) else {
            return Touch::NotOurs;
        };
        if !g.bit(page) {
            return Touch::NotOurs;
        }
        g.set(page, false);
        self.faults += 1;
        self.range_faults += 1;
        if who == Who::Refresh {
            OURS[OURS_REFRESH].fetch_add(1, Relaxed);
            return Touch::Again;
        }
        if g.fired.len() < g.fired.capacity() {
            g.fired.push(page);
        }
        self.note(event(0));
        Touch::Done
    }

    fn note(&mut self, event: Event) {
        if self.events.len() < self.events.capacity() {
            self.events.push(event);
        } else {
            self.lost += 1;
        }
    }

    /// `page` is to be guarded again after a refresh read it: whether it is
    /// still ours to guard (the record says so from here on).
    fn again(&mut self, page: usize) -> bool {
        if let Some(s) = self.samples.get_mut(&page) {
            if s.done || s.armed {
                return false;
            }
            s.armed = true;
            return true;
        }
        match self.guarded.iter_mut().find(|g| g.from <= page && page < g.to) {
            Some(g) if !g.bit(page) => {
                g.set(page, true);
                true
            }
            _ => false,
        }
    }

    /// The guard of `page` could not be set again.
    fn not_again(&mut self, page: usize) {
        if self.samples.contains_key(&page) {
            self.end(page, End::Gone);
        } else if let Some(g) = self.guarded.iter_mut().find(|g| g.from <= page && page < g.to) {
            g.set(page, false);
        }
    }
}

/// Whether `page` landed in `frame` is one of those sampled, one in `every`.
fn sampled(page: usize, frame: u64, every: u64) -> bool {
    let h = ((page / PAGE) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
    (h.wrapping_add(frame.wrapping_mul(0x632b_e5ab))) % every == 0
}

static BOOK: Mutex<Option<Book>> = Mutex::new(None);

thread_local! {
    /// Whether this thread holds [`BOOK`]: a fault of its then cannot wait
    /// for it (none is expected: nothing under the lock reads title memory).
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

fn with_book<R>(f: impl FnOnce(&mut Book) -> R) -> R {
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    HOLDING.with(|h| h.set(true));
    let out = f(book.get_or_insert_with(Book::new));
    HOLDING.with(|h| h.set(false));
    out
}

/// The fault handler (`crate::watch`), first of all for a guard page's fault
/// at `at` (a write or a read) by instruction `rip`, stack at `rsp`: whether
/// it was ours. The access is then made again.
///
/// A guard fault in a range that ever had a guard of ours ([`DOMAIN`]) is
/// always ours, counted or not: passed on, it would end the process (run
/// ab37-r6-landreads: a sample's guard set again after its record went, hit
/// by the title's `memcpy`), or fail a copy of ours that then guards the page
/// again for good (`crate::watch::rearm_guard`).
pub(crate) fn fault(at: usize, write: bool, rip: usize, rsp: usize) -> bool {
    if !ACTIVE.load(Relaxed) {
        return false;
    }
    let began = std::time::Instant::now();
    let ours = fault_ours(at, write, rip, rsp);
    if ours {
        FAULT_COST[0].fetch_add(1, Relaxed);
        FAULT_COST[1].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    }
    ours
}

/// Guard faults of ours handled, nanoseconds in [`fault`] (waits for the
/// card's bytes included), guards set (changes of protection to a guard).
static FAULT_COST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// [`FAULT_COST`], taken (`crate::cardclass`'s line of the rule).
pub(crate) fn fault_cost() -> (u64, u64, u64) {
    (FAULT_COST[0].swap(0, Relaxed), FAULT_COST[1].swap(0, Relaxed), FAULT_COST[2].swap(0, Relaxed))
}

/// [`fault`]'s work.
fn fault_ours(at: usize, write: bool, rip: usize, rsp: usize) -> bool {
    let page = at & !(PAGE - 1);
    let (who, site) = classify(rip, rsp);
    // SAFETY: no preconditions.
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let holding = HOLDING.with(Cell::get);
    let counted = if holding { None } else { counted(page, who, write, tid, site, rip) };
    let ours = match counted {
        Some(true) => true,
        _ if in_domain(page) => {
            STRAYS.fetch_add(1, Relaxed);
            OURS[OURS_STRAYS].fetch_add(1, Relaxed);
            true
        }
        _ => false,
    };
    // `crate::cardall`: a read of memory whose shader writes the card keeps,
    // by the title's code (or a library's): the card's bytes come into title
    // memory before the read is made again (waited for here, a while at
    // most). Not for code of ours, which may hold what the fetch needs.
    if ours && !write && !holding && who.titles() {
        crate::cardall::read_fault(page, who, tid, site);
    }
    ours
}

/// [`fault`]'s count: whether a record took the touch (`None`: no book).
fn counted(page: usize, who: Who, write: bool, tid: u32, site: usize, rip: usize) -> Option<bool> {
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let book = book.as_mut()?;
    // Who called the routine of ours that touched a sample (a sample's only:
    // the walk costs some microseconds).
    if who == Who::Ours && book.samples.get(&page).is_some_and(|s| s.armed) {
        book.chain = chain(rip);
    }
    Some(match book.touched(page, who, write, tid, site) {
        Touch::NotOurs => false,
        Touch::Done => true,
        Touch::Again => {
            let kept = REARM.with(|r| match r.try_borrow_mut() {
                Ok(mut v) if v.len() < v.capacity() => {
                    v.push(page);
                    true
                }
                _ => false,
            });
            if !kept {
                book.rearm_lost += 1;
                book.not_again_quiet(page);
            }
            true
        }
    })
}

impl Book {
    /// [`Book::not_again`] from the fault handler: a sample that cannot be
    /// guarded again ends as read by refreshes; a page of a range waits for
    /// the next frame.
    fn not_again_quiet(&mut self, page: usize) {
        if self.samples.contains_key(&page) {
            self.end(page, End::Landed);
        } else if let Some(g) = self.guarded.iter_mut().find(|g| g.from <= page && page < g.to)
            && g.fired.len() < g.fired.capacity()
        {
            g.fired.push(page);
        }
    }
}

/// Sets the guard on `[at, at + len)` if it is plain read-write memory
/// (checked by the protection it had: the first page's); whether it was.
fn guard(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_GUARD, PAGE_READWRITE, VirtualProtect};
    let mut old = 0;
    FAULT_COST[2].fetch_add(1, Relaxed);
    // SAFETY: a protection change of title memory; a range not committed
    // is refused.
    if unsafe { VirtualProtect(at as *const _, len, PAGE_READWRITE | PAGE_GUARD, &mut old) } == 0 {
        return false;
    }
    // (Guarded already: by ours, as [`DOMAIN`] holds it, whose record has
    // gone. It is this record's now.)
    if old != PAGE_READWRITE && old != PAGE_READWRITE | PAGE_GUARD {
        let mut was = 0;
        // SAFETY: as above: what it was, again.
        unsafe { VirtualProtect(at as *const _, len, old, &mut was) };
        return false;
    }
    true
}

/// Takes our guard off `[at, at + len)` where it is still there (read-write
/// with the guard flag, nothing else).
fn unguard(at: usize, len: usize) {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READWRITE, VirtualProtect, VirtualQuery};
    let end = at + len;
    let mut here = at;
    while here < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of an address.
        if unsafe { VirtualQuery(here as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return;
        }
        let next = (info.BaseAddress as usize + info.RegionSize).min(end).max(here + PAGE);
        if info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE | PAGE_GUARD {
            let mut old = 0;
            // SAFETY: as `guard`.
            unsafe { VirtualProtect(here as *const _, next - here, PAGE_READWRITE, &mut old) };
        }
        here = next;
    }
}

/// [`Mark`]'s end: the pages a refresh took the guard off are guarded again.
fn guard_again(pages: &[usize]) {
    let pages: Vec<usize> = with_book(|b| pages.iter().copied().filter(|&p| b.again(p)).collect());
    let failed: Vec<usize> = pages.into_iter().filter(|&p| !guard(p, PAGE)).collect();
    if !failed.is_empty() {
        with_book(|b| failed.iter().for_each(|&p| b.not_again(p)));
    }
}

/// A landing (`crate::land`) put new bytes into these 4 KiB pages of
/// `copy` at the title's own address (page, bytes put): an earlier sample
/// there ends, and some become samples.
pub(crate) fn landed_pages(copy: &crate::shadow::Shadow, pages: &[(usize, u32)]) {
    if pages.is_empty() || !on() {
        return;
    }
    let frame = crate::frame::current();
    let (start, len) = copy.span();
    let id = copy.id();
    // (Its pages are ours to claim before any gets a guard: [`fault`].)
    let watched = copy.kernel_watched()
        && domain_add(start as usize & !(PAGE - 1), ((start + len) as usize).next_multiple_of(PAGE));
    let most = pages_asked().unwrap_or(DEFAULT_PAGES);
    let arm: Vec<usize> = with_book(|b| {
        let mut arm = Vec::new();
        for &(page, bytes) in pages {
            b.landed_over(page);
            if watched && b.wanted(id, start, len, frame, page, most, every()) {
                b.arm(id, page, bytes, frame);
                arm.push(page);
            }
        }
        arm
    });
    if arm.is_empty() {
        return;
    }
    crate::cardclass::armed(&arm);
    ACTIVE.store(true, Relaxed);
    let refused: Vec<usize> = arm.into_iter().filter(|&p| crate::watch::guarded(p, p + PAGE) || !guard(p, PAGE)).collect();
    if !refused.is_empty() {
        with_book(|b| refused.iter().for_each(|&p| b.refused(p)));
    }
}

/// `fetched` bytes of `copy` came back from the card and `landed` of them
/// went into title memory.
pub(crate) fn fetched_landed(copy: &crate::shadow::Shadow, fetched: u64, landed: u64) {
    if !on() {
        return;
    }
    let (start, len) = copy.span();
    with_book(|b| {
        let t = b.tally(copy.id(), start, len);
        t.fetched += fetched;
        t.landed += landed;
    });
}

/// A refresh of `copy` compared `bytes` of landed pages that it held
/// already (the echo).
pub(crate) fn echo(copy: &crate::shadow::Shadow, bytes: u64) {
    if bytes == 0 || !on() {
        return;
    }
    let (start, len) = copy.span();
    with_book(|b| b.tally(copy.id(), start, len).echo += bytes);
}

/// Title memory `[at, at + len)` changes (mapped, unmapped, freed): our
/// guards there go, and their records.
pub(crate) fn forget(at: usize, len: usize) {
    if !ACTIVE.load(Relaxed) || len == 0 {
        return;
    }
    FORGOTTEN.fetch_add(1, Relaxed);
    let end = at.saturating_add(len);
    let (pages, ranges): (Vec<usize>, Vec<(usize, usize)>) = with_book(|b| {
        let pages = b.samples.range(at & !(PAGE - 1)..end).filter(|(_, s)| s.armed).map(|(&p, _)| p).collect();
        let ranges = b.guarded.iter().map(|g| (g.from.max(at), g.to.min(end))).filter(|(a, z)| a < z).collect();
        (pages, ranges)
    });
    if pages.is_empty() && ranges.is_empty() {
        return;
    }
    for &p in &pages {
        unguard(p, PAGE);
    }
    for &(a, z) in &ranges {
        unguard(a, z - a);
    }
    with_book(|b| {
        for &p in &pages {
            b.end(p, End::Gone);
        }
        for &(a, z) in &ranges {
            if let Some(g) = b.guarded.iter_mut().find(|g| g.from <= a && z <= g.to) {
                let mut p = a.next_multiple_of(PAGE).max(g.from);
                while p < z {
                    g.set(p, false);
                    p += PAGE;
                }
            }
        }
    });
}

/// Guards every page of `[from, to)` (whole pages inside it) that is plain
/// read-write memory the guards of `crate::watch` leave alone, and keeps
/// them guarded: a touch is told, and the page guarded again the next frame.
pub(crate) fn guard_range(from: usize, to: usize) {
    let (from, to) = (from.next_multiple_of(PAGE), to & !(PAGE - 1));
    if from >= to || !crate::safecopy::on() || !domain_add(from, to) {
        return;
    }
    let _ = own_image();
    let added = with_book(|b| {
        if b.guarded.iter().any(|g| g.from < to && from < g.to) {
            return false;
        }
        b.guarded.push(Guarded::new(from, to));
        true
    });
    if added {
        ACTIVE.store(true, Relaxed);
        arm_range(from, to);
    }
}

/// The pages of the guarded range `[from, to)` with no guard now, that may
/// have one, get it.
fn arm_range(from: usize, to: usize) {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery};
    let mut here = from;
    while here < to {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of an address.
        if unsafe { VirtualQuery(here as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return;
        }
        let next = (info.BaseAddress as usize + info.RegionSize).min(to).max(here + PAGE);
        if info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE && !crate::watch::guarded(here, next) {
            let set = |on: bool| {
                with_book(|b| {
                    if let Some(g) = b.guarded.iter_mut().find(|g| g.from <= here && next <= g.to) {
                        let mut p = here;
                        while p < next {
                            g.set(p, on);
                            p += PAGE;
                        }
                        true
                    } else {
                        false
                    }
                })
            };
            if set(true) && !guard(here, next - here) {
                set(false);
            }
        }
        here = next;
    }
}

/// Takes the guard off `[from, to)` and forgets the range. (The record goes
/// first: a page guarded again meanwhile by the rescan of [`frame`] would
/// otherwise keep a guard with no record; a fault on a page still guarded
/// after the record went is claimed by [`DOMAIN`].)
pub(crate) fn unguard_range(from: usize, to: usize) {
    let (from, to) = (from.next_multiple_of(PAGE), to & !(PAGE - 1));
    let found = with_book(|b| {
        let found = b.guarded.iter().any(|g| g.from < to && from < g.to);
        b.guarded.retain(|g| !(g.from < to && from < g.to));
        found
    });
    if found {
        unguard(from, to - from);
    }
}

/// `crate::cardall`: title memory `[from, to)` (a copy's, whole pages) may get
/// guards of ours, in parts, from here on ([`DOMAIN`] holds it as one range:
/// the parts take no room of their own). False if there is no room.
pub(crate) fn claim(from: usize, to: usize) -> bool {
    from < to && domain_add(from & !(PAGE - 1), to.next_multiple_of(PAGE))
}

/// [`guard_range`] for `crate::cardall`, of `[from, to)` (whole pages):
/// whether every page of it has the guard now. If not all could have it
/// (memory that is not plain read-write, `crate::watch`'s guarded blocks,
/// the range or part of it guarded already, no room), none keeps it.
pub(crate) fn guard_range_all(from: usize, to: usize) -> bool {
    if from >= to || !from.is_multiple_of(PAGE) || !to.is_multiple_of(PAGE) || !crate::safecopy::on() || !domain_add(from, to) {
        return false;
    }
    let _ = own_image();
    let added = with_book(|b| {
        if b.guarded.iter().any(|g| g.from < to && from < g.to) {
            return false;
        }
        b.guarded.push(Guarded::new(from, to));
        true
    });
    if !added {
        return false;
    }
    ACTIVE.store(true, Relaxed);
    arm_range(from, to);
    let pages = (to - from) / PAGE;
    let all = with_book(|b| b.guarded.iter().find(|g| g.from == from && g.to == to).is_some_and(|g| g.armed() == pages));
    if !all {
        unguard_part(from, to);
    }
    all
}

/// The kernel is about to write or read `[at, at + len)` for the title
/// (`crate::cardall::kernel_access`): our guards on its pages come off now,
/// their records left as they are. The kernel's access would take a guard
/// off itself, with no fault for us to see, and fail (measured: a file read
/// into a guarded page fails with `STATUS_GUARD_PAGE_VIOLATION` and leaves
/// the page plain read-write). A page still in a guarded range gets its
/// guard back with the next opening of it for a refresh, or the rescan.
pub(crate) fn kernel_open(at: usize, len: usize) {
    if !ACTIVE.load(Relaxed) || len == 0 {
        return;
    }
    let (from, to) = (at & !(PAGE - 1), at.saturating_add(len).next_multiple_of(PAGE));
    // (Asked of the book first: most of the kernel's accesses meet no guard
    // of ours, and then cost no query of the protections.)
    let meets = with_book(|b| b.guarded.iter().any(|g| g.from < to && from < g.to) || b.samples.range(from..to).next().is_some());
    if meets {
        unguard(from, to - from);
    }
}

/// Takes the guard off the pages of `[from, to)` (every page it touches) that
/// lie in guarded ranges, and leaves them out of those ranges from here on:
/// a range is cut around them, what is left of it stays guarded.
pub(crate) fn unguard_part(from: usize, to: usize) {
    let (from, to) = (from & !(PAGE - 1), to.next_multiple_of(PAGE));
    if from >= to || !ACTIVE.load(Relaxed) {
        return;
    }
    // (Only where a range of ours was: `crate::watch`'s guards are left alone.)
    let cut: Vec<(usize, usize)> = with_book(|b| {
        let mut cut: Vec<(usize, usize)> = Vec::new();
        let mut rest: Vec<Guarded> = Vec::new();
        b.guarded.retain(|g| {
            if g.to <= from || to <= g.from {
                return true;
            }
            cut.push((from.max(g.from), to.min(g.to)));
            for (a, z) in [(g.from, from.max(g.from)), (to.min(g.to), g.to)] {
                if a >= z {
                    continue;
                }
                let mut part = Guarded::new(a, z);
                let mut p = a;
                while p < z {
                    if g.bit(p) {
                        part.set(p, true);
                    }
                    p += PAGE;
                }
                part.fired.extend(g.fired.iter().copied().filter(|&p| a <= p && p < z));
                rest.push(part);
            }
            false
        });
        b.guarded.extend(rest);
        cut
    });
    for (a, z) in cut {
        unguard(a, z - a);
    }
}

/// For `crate::cardall`'s line, since [`our_faults`] last asked: refreshes'
/// faults on guarded ranges (each a 4 KiB page whose guard came off, to go
/// back on when the refresh is done), guard faults of ours with no record
/// (claimed by [`DOMAIN`]), and of [`open_for_refresh`]: stretches opened,
/// pages opened, pages guarded again, nanoseconds; changes of protection
/// made for them (opening and guarding again), questions of the system's
/// regions, and runs guarded again after title memory changed meanwhile
/// ([`FORGOTTEN`]).
static OURS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const OURS_REFRESH: usize = 0;
const OURS_STRAYS: usize = 1;
const OURS_OPENS: usize = 2;
const OURS_OPENED: usize = 3;
const OURS_AGAIN: usize = 4;
const OURS_NS: usize = 5;
const OURS_CHANGES: usize = 6;
const OURS_QUERIES: usize = 7;
const OURS_CHANGED_RUNS: usize = 8;

/// [`OURS`], taken.
pub(crate) fn our_faults() -> [u64; 9] {
    std::array::from_fn(|i| OURS[i].swap(0, Relaxed))
}

/// `VICTORY_GUARD_AGAIN_REGIONS` (on unless `0`): a run of pages
/// [`Opened`] guards again after title memory changed meanwhile
/// ([`FORGOTTEN`]), or whose guarding as one failed, is guarded a region of
/// the system's at a time (one question and one change of protection a
/// region, [`guard_by_regions`]) instead of a page at a time (one change of
/// protection a page: 726 pages took 2.9 ms in a frame). `0`: a page at a
/// time, as before.
pub(crate) fn guard_again_by_regions() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_GUARD_AGAIN_REGIONS").ok().is_none_or(|v| v.trim() != "0"))
}

/// How many times [`forget`] was called: a stretch opened before one and
/// guarded again after is guarded page by page, each page's protection
/// looked at ([`Opened`]).
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

/// The pages [`open_for_refresh`] took the guard off, guarded again when it
/// ends (those still ours to guard then).
pub(crate) struct Opened {
    /// Runs of pages (first, end).
    runs: Vec<(usize, usize)>,
    /// [`FORGOTTEN`] when they were opened.
    forgotten: u64,
    /// Whether runs are cut at the watch's blocks ([`WATCH_BLOCK`]), opened
    /// and guarded again.
    cut: bool,
    /// The pages of the ranges asked whose guard a touch took off since
    /// they were last guarded (a write of the title's, as a rule), in order.
    fired: Vec<usize>,
}

impl Opened {
    /// [`Opened::fired`]: pages a touch took the guard off, in order.
    pub(crate) fn fired(&self) -> &[usize] {
        &self.fired
    }

    /// [`Opened::fired`], taken (what is opened stays so until this ends).
    pub(crate) fn take_fired(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.fired)
    }
}

/// `crate::cardall`'s count: the pages of `[from, to)` whose guard a touch
/// took off since they were last guarded, in order (as [`Opened::fired`],
/// where nothing is opened).
pub(crate) fn fired_in(from: usize, to: usize) -> Vec<usize> {
    if !ACTIVE.load(Relaxed) || from >= to {
        return Vec::new();
    }
    let mut fired: Vec<usize> = with_book(|b| {
        b.guarded
            .iter()
            .filter(|g| g.from < to && from < g.to)
            .flat_map(|g| g.fired.iter().copied().filter(|&p| p + PAGE > from && p < to))
            .collect()
    });
    fired.sort_unstable();
    fired.dedup();
    fired
}

/// The guards of `crate::watch` are on whole blocks of this many bytes: a
/// run guarded again as one stays within one ([`guard`] looks at the
/// protection of its first page only).
const WATCH_BLOCK: usize = 64 << 10;

/// `crate::cardall`: a refresh is about to read title memory `[from, to)`,
/// pages of which have our read guard. The guard comes off them now, a run of
/// pages at a time (one change of protection a run, where each page would
/// otherwise fault, the fault handler take the book's lock and the page be
/// guarded again on its own), and goes back on when what this returns ends.
/// Pages read meanwhile by others are not seen by the guard: as the pages a
/// refresh reads are not until it is done.
pub(crate) fn open_for_refresh(from: usize, to: usize) -> Opened {
    open_ranges(&[(from, to)], true)
}

/// [`open_for_refresh`] of all of `ranges` at once (in order), for one
/// refresh of a copy instead of one opening a part (`crate::cardall`'s
/// `VICTORY_CARD_OWNS_ALL_OPEN_ONCE`): one look at the book, runs of pages
/// not cut at the watch's blocks (only view memory needs that, and
/// `crate::cardall` opens none: it owns no view memory when it opens).
/// The guards stay off until what this returns ends: a title read of those
/// pages meanwhile is not seen, as with one part's opening, for the whole
/// refresh instead.
pub(crate) fn open_for_refresh_all(ranges: &[(usize, usize)]) -> Opened {
    open_ranges(ranges, false)
}

/// [`open_for_refresh`] and [`open_for_refresh_all`]: runs cut at the
/// watch's blocks or not (`cut`).
fn open_ranges(ranges: &[(usize, usize)], cut: bool) -> Opened {
    let mut opened = Opened { runs: Vec::new(), forgotten: 0, cut, fired: Vec::new() };
    if !ACTIVE.load(Relaxed) || ranges.iter().all(|r| r.0 >= r.1) {
        return opened;
    }
    let began = std::time::Instant::now();
    // (Before the book is looked at: a forget after it is seen.)
    opened.forgotten = FORGOTTEN.load(Relaxed);
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut fired: Vec<usize> = Vec::new();
    with_book(|b| {
        for &(from, to) in ranges.iter().filter(|r| r.0 < r.1) {
            let (from, to) = (from & !(PAGE - 1), to.next_multiple_of(PAGE));
            for g in b.guarded.iter_mut().filter(|g| g.from < to && from < g.to) {
                fired.extend(g.fired.iter().copied().filter(|&p| from <= p && p < to));
                let (mut p, end) = (from.max(g.from), to.min(g.to));
                while p < end {
                    if g.bit(p) {
                        g.set(p, false);
                        match runs.last_mut() {
                            Some(r) if r.1 == p && !(cut && p.is_multiple_of(WATCH_BLOCK)) => r.1 = p + PAGE,
                            _ => runs.push((p, p + PAGE)),
                        }
                    }
                    p += PAGE;
                }
            }
        }
    });
    fired.sort_unstable();
    fired.dedup();
    opened.fired = fired;
    if runs.is_empty() {
        return opened;
    }
    // (Runs of neighbouring guarded ranges, or of ranges asked out of
    // order, made one where they meet: one change of protection for each
    // stretch of pages opened.)
    runs.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(runs.len());
    for (a, z) in runs {
        match merged.last_mut() {
            Some(r) if r.1 == a && !(cut && a.is_multiple_of(WATCH_BLOCK)) => r.1 = z,
            _ => merged.push((a, z)),
        }
    }
    let runs = merged;
    for &(a, z) in &runs {
        unguard_run(a, z - a);
    }
    OURS[OURS_CHANGES].fetch_add(runs.len() as u64, Relaxed);
    OURS[OURS_OPENS].fetch_add(1, Relaxed);
    OURS[OURS_OPENED].fetch_add(runs.iter().map(|r| ((r.1 - r.0) / PAGE) as u64).sum(), Relaxed);
    OURS[OURS_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    opened.runs = runs;
    opened
}

/// Takes our guard off `[at, at + len)`, pages each of which had it (their
/// bits were set): one change of protection. Not [`unguard`], which asks
/// Windows first: the question walks the page tables to the end of the
/// pages alike, here the whole guarded stretch around the part a refresh
/// takes. If the first page was neither read-write with the guard nor
/// read-write (a touch took the guard meanwhile), it gets back what it had.
/// (Nothing but our guards changes the protection of the memory
/// `crate::cardall` guards: it owns no view memory when this is used, the
/// only memory `crate::watch` makes read-only.)
fn unguard_run(at: usize, len: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_GUARD, PAGE_READWRITE, VirtualProtect};
    let mut old = 0;
    // SAFETY: a protection change of title memory our guard is on.
    let done = unsafe { VirtualProtect(at as *const _, len, PAGE_READWRITE, &mut old) } != 0;
    if !done {
        // (Across regions: each on its own.)
        unguard(at, len);
        return;
    }
    if old != PAGE_READWRITE | PAGE_GUARD && old != PAGE_READWRITE {
        let mut was = 0;
        // SAFETY: as above: the first page as it was.
        unsafe { VirtualProtect(at as *const _, PAGE, old, &mut was) };
    }
}

/// [`guard`] of the pages `[a, z)` (all ours to guard again), each region
/// of the system's that holds part of them as one, a page at a time where
/// that fails (those that fail too into `failed`): the pages guarded. A
/// region the system says is not plain read-write committed memory (freed,
/// unmapped, made read-only meanwhile) is not changed: its pages go into
/// `failed` with no change of protection tried (as [`guard`] would refuse
/// them).
fn guard_by_regions(a: usize, z: usize, failed: &mut Vec<usize>) -> u64 {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READWRITE, VirtualQuery};
    let mut guarded = 0u64;
    let (mut changes, mut queries) = (0u64, 0u64);
    let mut here = a;
    while here < z {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        queries += 1;
        // SAFETY: a query of an address.
        let (next, plain) = if unsafe { VirtualQuery(here as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            (here + PAGE, true)
        } else {
            (
                (info.BaseAddress as usize + info.RegionSize).min(z).max(here + PAGE),
                info.State == MEM_COMMIT && (info.Protect == PAGE_READWRITE || info.Protect == PAGE_READWRITE | PAGE_GUARD),
            )
        };
        if !plain {
            let mut p = here;
            while p < next {
                failed.push(p);
                p += PAGE;
            }
            here = next;
            continue;
        }
        changes += 1;
        if guard(here, next - here) {
            guarded += ((next - here) / PAGE) as u64;
        } else {
            let mut p = here;
            while p < next {
                changes += 1;
                if guard(p, PAGE) {
                    guarded += 1;
                } else {
                    failed.push(p);
                }
                p += PAGE;
            }
        }
        here = next;
    }
    OURS[OURS_CHANGES].fetch_add(changes, Relaxed);
    OURS[OURS_QUERIES].fetch_add(queries, Relaxed);
    guarded
}

impl Drop for Opened {
    fn drop(&mut self) {
        if self.runs.is_empty() {
            return;
        }
        let began = std::time::Instant::now();
        let runs = std::mem::take(&mut self.runs);
        let cut = self.cut;
        // What is still ours to guard: in a range (not let go meanwhile),
        // its guard not set again by another. Runs of it, cut at the
        // watch's blocks (`cut`).
        let mut again: Vec<(usize, usize)> = Vec::new();
        with_book(|b| {
            for &(a, z) in &runs {
                let mut p = a;
                while p < z {
                    let Some(g) = b.guarded.iter_mut().find(|g| g.from <= p && p < g.to) else {
                        p += PAGE;
                        continue;
                    };
                    let end = z.min(g.to);
                    while p < end {
                        if !g.bit(p) {
                            g.set(p, true);
                            match again.last_mut() {
                                Some(r) if r.1 == p && !(cut && p.is_multiple_of(WATCH_BLOCK)) => r.1 = p + PAGE,
                                _ => again.push((p, p + PAGE)),
                            }
                        }
                        p += PAGE;
                    }
                }
            }
        });
        // Title memory changed meanwhile (mapped, unmapped, freed): each
        // page as it is now.
        let whole = FORGOTTEN.load(Relaxed) == self.forgotten;
        let regions = guard_again_by_regions();
        let mut failed: Vec<usize> = Vec::new();
        let mut guarded = 0u64;
        let mut changes = 0u64;
        if !whole {
            OURS[OURS_CHANGED_RUNS].fetch_add(again.len() as u64, Relaxed);
        }
        for (a, z) in again {
            // A run across the watch's blocks (not cut): each region of the
            // system's in it as one, before a page at a time. (A region has
            // one protection, which [`guard`] looks at by its first page: a
            // run guarded as one over a page made read-only meanwhile would
            // make it writable.)
            if whole && !cut && a / WATCH_BLOCK != (z - 1) / WATCH_BLOCK {
                guarded += guard_by_regions(a, z, &mut failed);
                continue;
            }
            if whole {
                changes += 1;
                if guard(a, z - a) {
                    guarded += ((z - a) / PAGE) as u64;
                    continue;
                }
            }
            // Title memory changed meanwhile, or the run's guarding failed:
            // a region at a time, each as the system says it is now
            // (`VICTORY_GUARD_AGAIN_REGIONS`), or a page at a time.
            if regions {
                guarded += guard_by_regions(a, z, &mut failed);
                continue;
            }
            let mut p = a;
            while p < z {
                changes += 1;
                if guard(p, PAGE) {
                    guarded += 1;
                } else {
                    failed.push(p);
                }
                p += PAGE;
            }
        }
        OURS[OURS_CHANGES].fetch_add(changes, Relaxed);
        if !failed.is_empty() {
            with_book(|b| failed.iter().for_each(|&p| b.not_again(p)));
        }
        OURS[OURS_AGAIN].fetch_add(guarded, Relaxed);
        OURS[OURS_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// Pages of the guarded ranges guarded now, and faults on them since the
/// last call.
pub(crate) fn guarded_stats() -> (usize, u64) {
    if !ACTIVE.load(Relaxed) {
        return (0, 0);
    }
    with_book(|b| (b.guarded.iter().map(Guarded::armed).sum(), std::mem::take(&mut b.range_faults)))
}

/// Once a frame: samples over or guarded too long go, pages of the guarded
/// ranges are guarded again, the touches of samples are counted. Returns
/// the touches of the guarded ranges.
pub(crate) fn frame() -> Vec<Event> {
    if !ACTIVE.load(Relaxed) {
        return Vec::new();
    }
    let began = std::time::Instant::now();
    let out = frame_now();
    FRAME_COST[0].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    out
}

/// [`frame`]'s nanoseconds and the pages of guarded ranges it guarded
/// again, since [`frame_cost`] last asked.
static FRAME_COST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`FRAME_COST`], taken.
pub(crate) fn frame_cost() -> (u64, u64) {
    (FRAME_COST[0].swap(0, Relaxed), FRAME_COST[1].swap(0, Relaxed))
}

fn frame_now() -> Vec<Event> {
    let frame = crate::frame::current();
    let (events, expire, again, rescan) = with_book(|b| {
        let events = if b.events.is_empty() { Vec::new() } else { std::mem::replace(&mut b.events, Vec::with_capacity(EVENTS)) };
        let mut expire = Vec::new();
        b.samples.retain(|&page, s| {
            if s.armed && frame > s.frame + EXPIRE_FRAMES {
                expire.push(page);
            }
            !s.done
        });
        let mut again = Vec::new();
        for g in &mut b.guarded {
            let n = g.fired.len().min(REARM_MOST);
            let fired: Vec<usize> = g.fired.drain(..n).collect();
            for page in fired {
                if !g.bit(page) {
                    g.set(page, true);
                    again.push(page);
                }
            }
        }
        let rescan: Vec<(usize, usize)> =
            if frame.is_multiple_of(RESCAN_FRAMES) { b.guarded.iter().map(|g| (g.from, g.to)).collect() } else { Vec::new() };
        // The samples' touches into their copies' lines.
        for e in events.iter().filter(|e| e.copy != 0 && e.who.titles() && !e.write) {
            if let Some(t) = b.tallies.get_mut(&e.copy) {
                t.pages.insert(e.page);
            }
        }
        // Where code of ours touched samples first, and the title read them.
        for e in events.iter().filter(|e| e.copy != 0 && (e.who == Who::Ours || !e.write && e.who.titles())) {
            *b.sites.entry((e.who, e.rip, e.chain)).or_default() += 1;
        }
        (events, expire, again, rescan)
    });
    for &p in &expire {
        unguard(p, PAGE);
    }
    FRAME_COST[1].fetch_add(again.len() as u64, Relaxed);
    let failed: Vec<usize> = again.into_iter().filter(|&p| !guard(p, PAGE)).collect();
    if !expire.is_empty() || !failed.is_empty() {
        with_book(|b| {
            for &p in &expire {
                b.end(p, End::Gone);
            }
            for &p in &failed {
                if let Some(g) = b.guarded.iter_mut().find(|g| g.from <= p && p < g.to) {
                    g.set(p, false);
                }
            }
        });
    }
    for (from, to) in rescan {
        arm_range(from, to);
    }
    // `VICTORY_CARD_CLASS` (`audit`, `1`): every touch, by the class of
    // the buffer touched.
    crate::cardclass::touched(&events);
    let mut ranges: Vec<Event> = events.into_iter().filter(|e| e.copy == 0).collect();
    ranges.shrink_to_fit();
    ranges
}

/// The lines, once in about 5 s (`frames`: the frame-rate line's, each
/// second).
pub(crate) fn log(frames: f64) {
    if !on() {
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
    let (tallies, lost, refused, rearm_lost, faults, pending, sites) = with_book(|b| {
        let tallies: Vec<Tally> = b
            .tallies
            .values_mut()
            .map(|t| {
                let fresh = Tally { start: t.start, len: t.len, budget: t.budget, ..Tally::default() };
                std::mem::replace(t, fresh)
            })
            .collect();
        b.tallies.retain(|_, t| t.budget.0 + 1000 > crate::frame::current());
        let pending = b.samples.values().filter(|s| s.armed && !s.done).count();
        (
            tallies,
            std::mem::take(&mut b.lost),
            std::mem::take(&mut b.refused),
            std::mem::take(&mut b.rearm_lost),
            std::mem::take(&mut b.faults),
            pending,
            std::mem::take(&mut b.sites),
        )
    });
    let strays = STRAYS.swap(0, Relaxed);
    let mb = |b: f64| b / frames / (1 << 20) as f64;
    let sum = |f: fn(&Tally) -> u64| tallies.iter().map(f).sum::<u64>();
    let landed_copies = tallies.iter().filter(|t| t.landed > 0).count();
    let pages: usize = tallies.iter().map(|t| t.pages.len()).sum();
    let (est_read, est_echo) = tallies.iter().map(Tally::estimates).fold((0.0, 0.0), |a, e| (a.0 + e.0, a.1 + e.1));
    tracing::info!(
        "landed and read, per frame (VICTORY_LAND_READS={}, one in {} landed pages sampled): {:.1} MB fetched, {:.1} MB landed in \
         {landed_copies} copies, {:.1} MB of landed pages compared again by refreshes (the echo); of it read by the title's CPU about \
         {:.2} MB ({pages} different pages seen read), read by the next refresh only about {:.1} MB; samples: {:.1} guarded a frame, \
         {:.1} read by refreshes, ended: {} read by the title's CPU, {} landed over after refreshes alone read them, {} landed over \
         unread, {} written first by the CPU, {} read first by our own code, {} let go; {pending} guarded now; {:.1} guard faults a \
         frame, {refused} samples refused (not plain read-write), {lost} touches and {rearm_lost} guards again not kept, \
         {strays} guard faults of ours with no record (claimed), ranges that may hold guards of ours {}",
        pages_asked().unwrap_or(0),
        every(),
        mb(sum(|t| t.fetched) as f64),
        mb(sum(|t| t.landed) as f64),
        mb(sum(|t| t.echo) as f64),
        mb(est_read),
        mb(est_echo),
        sum(|t| t.armed) as f64 / frames,
        sum(|t| t.echo_reads) as f64 / frames,
        sum(|t| t.read),
        sum(|t| t.echo_only),
        sum(|t| t.unread),
        sum(|t| t.wrote),
        sum(|t| t.ours),
        sum(|t| t.gone),
        faults as f64 / frames,
        DOMAIN_LEN.load(Relaxed),
    );
    // Where: code of ours that touched samples first, and the title's reads.
    for (who, what) in [(Who::Ours, "first touched by code of ours"), (Who::Title, "read by the title's CPU")] {
        let mut by: Vec<((usize, [usize; CHAIN]), u64)> = sites
            .iter()
            .filter(|((w, ..), _)| *w == who || who == Who::Title && w.titles())
            .map(|(&(_, site, chain), &n)| ((site, chain), n))
            .collect();
        if by.is_empty() {
            continue;
        }
        by.sort_unstable_by_key(|s| std::cmp::Reverse(s.1));
        let said: Vec<String> = by
            .iter()
            .take(8)
            .map(|&((site, chain), n)| {
                let mut at = place(site);
                for &c in chain.iter().filter(|&&c| c != 0) {
                    at.push_str(" < ");
                    at.push_str(&place(c));
                }
                format!("{at} {n}x")
            })
            .collect();
        tracing::info!(
            "landed and read, samples {what}, by where (instruction, or the caller of a library's; < who called it): {}",
            said.join("; ")
        );
    }
    let mut top: Vec<&Tally> = tallies.iter().filter(|t| t.landed > 0).collect();
    top.sort_unstable_by_key(|t| std::cmp::Reverse(t.landed));
    let lines: Vec<String> = top
        .iter()
        .take(8)
        .map(|t| {
            let (read, echo) = t.estimates();
            let ended = t.read + t.echo_only + t.unread + t.wrote + t.ours;
            format!(
                "{:#x}+{:#x} landed {:.2} MB (fetched {:.2}), read by the title's CPU about {:.3} MB ({} of {ended} samples, {} \
                 different pages), by the next refresh only about {:.2} MB (echo compared {:.2} MB)",
                t.start,
                t.len,
                mb(t.landed as f64),
                mb(t.fetched as f64),
                mb(read),
                t.read,
                t.pages.len(),
                mb(echo),
                mb(t.echo as f64),
            )
        })
        .collect();
    if !lines.is_empty() {
        tracing::info!("landed and read, the copies that landed most, per frame: {}", lines.join("; "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_read() {
        assert_eq!(parse_switch(None), None);
        assert_eq!(parse_switch(Some("0")), None);
        assert_eq!(parse_switch(Some("yes")), None);
        assert_eq!(parse_switch(Some("1")), Some(DEFAULT_PAGES));
        assert_eq!(parse_switch(Some(" 64 ")), Some(64));
        assert_eq!(parse_switch(Some("100000")), Some(4096));
    }

    #[test]
    fn samples_are_spread_and_held_to_their_number() {
        let mut b = Book::new();
        // One in 8, by address: some 1/8 of a run of pages.
        let n = (0..8192usize).filter(|&p| sampled(p * PAGE, 3, 8)).count();
        assert!((800..1250).contains(&n), "{n}");
        assert!((0..100usize).all(|p| sampled(p * PAGE, 0, 1)));
        // At most `most` a copy and frame, again in the next frame.
        let taken = (0..1000usize).filter(|&p| b.wanted(7, 0, 1 << 30, 5, p * PAGE, 4, 1)).count();
        assert_eq!(taken, 4);
        assert_eq!((0..1000usize).filter(|&p| b.wanted(8, 0, 1 << 30, 5, p * PAGE, 4, 1)).count(), 4);
        assert_eq!((0..1000usize).filter(|&p| b.wanted(7, 0, 1 << 30, 6, p * PAGE, 4, 1)).count(), 4);
    }

    fn armed(pages: &[usize]) -> Book {
        let mut b = Book::new();
        b.tally(1, 0x1000_0000, 0x10_0000);
        for &p in pages {
            b.arm(1, p, 1000, 0);
        }
        b
    }

    #[test]
    fn a_read_of_the_title_after_the_echo_is_counted_once() {
        let page = 0x1000_2000;
        let mut b = armed(&[page]);
        // The next refresh reads it: guarded again after it.
        assert_eq!(b.touched(page, Who::Refresh, false, 1, 0), Touch::Again);
        assert_eq!(b.touched(page, Who::Title, false, 1, 0), Touch::NotOurs, "no guard until it is set again");
        assert!(b.again(page));
        assert!(!b.again(page));
        // Then the title reads it.
        assert_eq!(b.touched(page, Who::Title, false, 9, 0x77), Touch::Done);
        let t = &b.tallies[&1];
        assert_eq!((t.echo_reads, t.read, t.read_bytes, t.echo_only, t.unread), (1, 1, 1000, 0, 0));
        assert_eq!(b.events, vec![Event { page, copy: 1, who: Who::Title, write: false, tid: 9, rip: 0x77, chain: [0; CHAIN] }]);
        // Over: nothing more of it, not even a landing over it.
        assert_eq!(b.touched(page, Who::Title, false, 1, 0), Touch::NotOurs);
        b.landed_over(page);
        assert_eq!(b.tallies[&1].read, 1);
        assert!(!b.again(page));
    }

    #[test]
    fn landed_over_unread_or_after_refreshes_alone() {
        let (a, c, d) = (0x1000_0000, 0x1000_1000, 0x1000_3000);
        let mut b = armed(&[a, c, d]);
        // `a`: the landing's merge reads it first.
        assert_eq!(b.touched(a, Who::Landing, false, 1, 0), Touch::Done);
        // `c`: read by a refresh, guarded again, then landed over.
        assert_eq!(b.touched(c, Who::Refresh, false, 1, 0), Touch::Again);
        assert!(b.again(c));
        b.landed_over(c);
        // `d`: written by the title first.
        assert_eq!(b.touched(d, Who::Library, true, 1, 0), Touch::Done);
        let t = &b.tallies[&1];
        assert_eq!((t.unread, t.echo_only, t.wrote, t.read), (1, 1, 1, 0));
        assert_eq!((t.unread_bytes, t.echo_only_bytes, t.wrote_bytes), (1000, 1000, 1000));
        // Pages that are no samples are not ours.
        assert_eq!(b.touched(0x2000_0000, Who::Title, false, 1, 0), Touch::NotOurs);
    }

    #[test]
    fn the_estimates_share_the_landed_bytes_out() {
        let t = Tally {
            landed: 1000,
            read_bytes: 100,
            echo_only_bytes: 300,
            unread_bytes: 600,
            ..Tally::default()
        };
        assert_eq!(t.estimates(), (100.0, 300.0));
        assert_eq!(Tally::default().estimates(), (0.0, 0.0));
    }

    #[test]
    fn a_guarded_range_tells_each_touch_once_until_guarded_again() {
        let mut b = Book::new();
        let (from, to) = (0x4000_0000usize, 0x4000_0000 + 16 * PAGE);
        b.guarded.push(Guarded::new(from, to));
        let page = from + 3 * PAGE;
        assert_eq!(b.touched(page, Who::Title, false, 1, 0), Touch::NotOurs, "not guarded yet");
        b.guarded[0].set(page, true);
        assert_eq!(b.guarded[0].armed(), 1);
        assert_eq!(b.touched(page, Who::Title, false, 4, 0x10), Touch::Done);
        assert_eq!(b.touched(page, Who::Title, false, 4, 0x10), Touch::NotOurs);
        assert_eq!(b.guarded[0].fired, vec![page]);
        assert_eq!(b.events, vec![Event { page, copy: 0, who: Who::Title, write: false, tid: 4, rip: 0x10, chain: [0; CHAIN] }]);
        assert_eq!(b.range_faults, 1);
        // A refresh: guarded again when it is done, not told.
        b.guarded[0].set(page, true);
        assert_eq!(b.touched(page, Who::Refresh, false, 4, 0), Touch::Again);
        assert!(b.again(page));
        assert_eq!(b.events.len(), 1);
        assert!(b.guarded[0].bit(page));
    }

    #[test]
    fn the_handler_never_grows_what_it_writes_to() {
        let mut b = armed(&[]);
        b.events = Vec::with_capacity(2);
        let from = 0x4000_0000usize;
        b.guarded.push(Guarded::new(from, from + 4 * PAGE));
        for i in 0..4 {
            b.guarded[0].set(from + i * PAGE, true);
        }
        let room = (b.events.capacity(), b.guarded[0].fired.capacity());
        for i in 0..4 {
            assert_eq!(b.touched(from + i * PAGE, Who::Title, false, 1, 0), Touch::Done);
        }
        assert_eq!((b.events.len(), b.lost), (room.0, 4 - room.0 as u64));
        assert_eq!(b.guarded[0].fired.len(), 4);
        assert_eq!((b.events.capacity(), b.guarded[0].fired.capacity()), room);
    }

    /// Run ab37-r6-landreads: a guard of ours whose record had gone, read by
    /// plain code (the title's `memcpy`), ended the process. Any guard fault
    /// in a range that had guards of ours is taken, record or not.
    #[test]
    fn a_guard_of_ours_with_no_record_is_taken_not_passed_on() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        assert!(crate::safecopy::on(), "the fault handler is installed with the copies of our own");
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        assert!(domain_add(at, at + PAGE));
        assert!(in_domain(at) && !in_domain(at + PAGE));
        ACTIVE.store(true, Relaxed);
        assert!(guard(at, PAGE));
        // Guarded already (a record of ours that went): taken as this one's.
        assert!(guard(at, PAGE));
        let strays = STRAYS.load(Relaxed);
        // SAFETY: our page; the guard's fault is taken and the read made again.
        let (first, last) = unsafe { ((at as *const u8).read_volatile(), ((at + PAGE - 1) as *const u8).read_volatile()) };
        assert_eq!((first, last), (0, 0));
        assert_eq!(STRAYS.load(Relaxed), strays + 1);
        // Gone with the fault: a write goes through without one.
        // SAFETY: as above.
        unsafe { (at as *mut u8).write_volatile(7) };
        assert_eq!(STRAYS.load(Relaxed), strays + 1);
        // SAFETY: ours, released once.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// `crate::cardall`'s guards: a range guarded whole or not at all, and cut
    /// around what is let go of it, the rest staying guarded.
    #[test]
    fn a_range_guarded_whole_is_cut_around_what_is_let_go() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
            VirtualFree, VirtualProtect, VirtualQuery,
        };
        assert!(crate::safecopy::on(), "the fault handler is installed with the copies of our own");
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 8 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        let protect = |p: usize| {
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a query of an address of ours.
            unsafe { VirtualQuery(p as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
            info.Protect
        };
        let guarded = || (0..8).map(|i| protect(at + i * PAGE) == PAGE_READWRITE | PAGE_GUARD).collect::<Vec<bool>>();
        let records = || {
            with_book(|b| {
                let mut r: Vec<(usize, usize, usize)> =
                    b.guarded.iter().filter(|g| at <= g.from && g.to <= at + 8 * PAGE).map(|g| (g.from - at, g.to - at, g.armed())).collect();
                r.sort_unstable();
                r
            })
        };
        assert!(claim(at, at + 8 * PAGE));
        assert!(guard_range_all(at, at + 8 * PAGE));
        assert_eq!(records(), vec![(0, 8 * PAGE, 8)]);
        assert_eq!(guarded(), [true; 8]);
        // Two pages let go: the range is cut around them.
        unguard_part(at + 3 * PAGE, at + 5 * PAGE);
        assert_eq!(records(), vec![(0, 3 * PAGE, 3), (5 * PAGE, 8 * PAGE, 3)]);
        assert_eq!(guarded(), [true, true, true, false, false, true, true, true]);
        // Over what is guarded: refused, nothing changes.
        assert!(!guard_range_all(at + 2 * PAGE, at + 4 * PAGE));
        assert_eq!(records(), vec![(0, 3 * PAGE, 3), (5 * PAGE, 8 * PAGE, 3)]);
        // A page that is not plain read-write: none of the range keeps a guard.
        let mut old = 0;
        // SAFETY: a page of ours.
        unsafe { VirtualProtect((at + 4 * PAGE) as *const _, PAGE, PAGE_READONLY, &mut old) };
        assert!(!guard_range_all(at + 3 * PAGE, at + 5 * PAGE));
        assert_eq!(records(), vec![(0, 3 * PAGE, 3), (5 * PAGE, 8 * PAGE, 3)]);
        assert_eq!((protect(at + 3 * PAGE), protect(at + 4 * PAGE)), (PAGE_READWRITE, PAGE_READONLY));
        // All of it let go.
        unguard_part(at, at + 8 * PAGE);
        assert!(records().is_empty());
        assert!((0..8).filter(|&i| i != 4).all(|i| protect(at + i * PAGE) == PAGE_READWRITE));
        // SAFETY: ours, released once.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// A stretch opened for a refresh while title memory changed
    /// ([`FORGOTTEN`]) is guarded again a region at a time, a page made
    /// read-only meanwhile left so; the kernel's access takes our guards off
    /// first, the records kept ([`kernel_open`]).
    #[test]
    fn an_opened_stretch_is_guarded_again_by_regions_and_opened_for_the_kernel() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
            VirtualFree, VirtualProtect, VirtualQuery,
        };
        assert!(crate::safecopy::on(), "the fault handler is installed with the copies of our own");
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 8 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        let protect = |p: usize| {
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a query of an address of ours.
            unsafe { VirtualQuery(p as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
            info.Protect
        };
        let guarded = || (0..8).map(|i| protect(at + i * PAGE) == PAGE_READWRITE | PAGE_GUARD).collect::<Vec<bool>>();
        assert!(claim(at, at + 8 * PAGE));
        assert!(guard_range_all(at, at + 8 * PAGE));
        let opened = open_for_refresh_all(&[(at, at + 8 * PAGE)]);
        assert_eq!(guarded(), [false; 8]);
        FORGOTTEN.fetch_add(1, Relaxed);
        let mut old = 0;
        // SAFETY: a page of ours.
        unsafe { VirtualProtect((at + 5 * PAGE) as *const _, PAGE, PAGE_READONLY, &mut old) };
        drop(opened);
        assert_eq!(guarded(), [true, true, true, true, true, false, true, true]);
        assert_eq!(protect(at + 5 * PAGE), PAGE_READONLY);
        // The kernel's access: every page it touches.
        kernel_open(at + PAGE + 7, 2 * PAGE);
        assert_eq!(guarded(), [true, false, false, false, true, false, true, true]);
        assert_eq!(with_book(|b| b.guarded.iter().filter(|g| g.from < at + 8 * PAGE && at < g.to).count()), 1, "records kept");
        unguard_part(at, at + 8 * PAGE);
        // SAFETY: ours, released once.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }
}
