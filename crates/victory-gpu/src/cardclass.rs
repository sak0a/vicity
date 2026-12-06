//! Buffer classes from the title's own creation call (`VICTORY_CARD_CLASS`;
//! off by default; round 29). After larp's `crates/larp-gpu/src/wcheap.rs`
//! (the rule) and `crates/larp-game/src/hooks.rs` (where the title says it);
//! `D:\victory-runs\research\cnf-larp-fable.md`, section 3 and ideas 1 to 4.
//!
//! Today what is snapshotted, compared, fetched back and landed is decided by
//! watching memory: every range a list declares written by its shaders. The
//! title says more where it makes a buffer: `gbuf_create_resource` is given
//! the buffer's bind flags and memory flags, and allocates its memory
//! (`victory_loader::title_buffers` detours it, and the calls around it, to
//! the functions here). A buffer is, by those (after larp's `wcheap`):
//!
//! - **card-owned**: its memory allocated by the creation, in the
//!   write-combined heap (CPU kind `mem_flags & 3` 0 or 1, the memory seen
//!   write-combined by `crate::watch`), a GPU-write bind (unordered access
//!   0x80, or the copy destinations 0x104 and 0x108), no readback mark
//!   (`(mem_flags >> 3) & 2`), not a ring member (made inside
//!   `gbuf_ring_fill`): what the card writes there the CPU is not expected
//!   to read;
//! - **readback**: bind 0x80 with the readback mark: the title reads it;
//! - **CPU-written**: no GPU-write bind (the CPU writes it, the card reads);
//! - **other**: textures, and buffers the card writes that are left out of
//!   the first class (ring members, not write-combined, another CPU kind),
//!   each counted. Buffers made on memory the creation did not allocate (a
//!   view inside another buffer, a pool's) are counted and get no record.
//!
//! Records live from the creation to `gbuf_release_parts` (or a creation
//! over the same memory). The switch:
//!
//! - `census`: nothing changes. Every 5 s a line (`victory_gpu::cardclass`):
//!   buffers and MB alive by class; per frame, of the title memory copies,
//!   the bytes compared after submissions, the bytes fetched back and the
//!   bytes landed (that changed title memory), the MB in each class and in no
//!   record (textures, windows outside buffers); write unlocks of CPU-written
//!   buffers; table fills against table binds.
//! - `audit`: as `census`, and the landing read guard of `crate::landreads`
//!   is on (as `VICTORY_LAND_READS=1` unless that says more), and a few
//!   card-owned buffers with landed bytes are guarded whole in turn
//!   (`VICTORY_CARD_CLASS_GUARDS`, 8; 0: none): CPU reads are counted by class
//!   and, for card-owned buffers, by the title's instruction. Steps of ours on
//!   the CPU that read card-owned memory are counted. "CPU reads of
//!   card-owned buffers" must stay 0 for `1` to be safe.
//! - `1` (round 29b): `crate::cardall`'s general rule runs, with these
//!   classes as what it may own ([`drives`], `crate::cardall::class_rule`):
//!   the declared shader writes in the whole pages of card-owned buffers, in
//!   copies in the card's memory, are not snapshotted, compared on the card,
//!   fetched or landed, and every such page carries the read guard. What the
//!   title's CPU writes there goes up, the dwords it changed; a write fault
//!   changes no class. The first read of such a buffer by the CPU (the
//!   title's code, a library's, the kernel's for the title, a step of ours)
//!   waits while what the card holds of the buffer, all of it, is fetched
//!   into title memory. If that fetch changed title memory (the card had
//!   written it), the buffer is readback from then on, and its creation site
//!   (the title's return address, its bind, memory flags and size) with it:
//!   buffers made there later start readback; if it changed nothing, the
//!   read counts as unchanged and no class changes
//!   ([`Why::ReadSite`]). `VICTORY_CARD_CLASS_READ_SITES=<hex>,...` names
//!   sites (return addresses, as title offsets) that start readback from the
//!   first frame, whatever the flags and size. `1` runs none of the census's
//!   or the audit's work (no landing guard, no buffers guarded in turn, no
//!   count of the bytes moved by class, no count of our steps' reads): its
//!   line says what the rule leaves on the card and what its guard cost.
//!   Steps of ours on the CPU that read owned memory get it fetched before
//!   they run (no fault, no guard set again per read), and their buffers'
//!   creation sites start readback from then on; another read by code of
//!   ours gives its buffer back without a wait.
//! - `bare` (round 29b): `1` with no read protection at all, for measurement
//!   only and UNSAFE (said so in the log): no guard, no fetch for a read.
//!
//! With `audit`, the line of reads names, per instruction that read
//! card-owned memory, the buffers it read: their size, bind, memory flags,
//! creation site, and how much the card wrote of them (bytes landed into
//! title memory that changed it, since they were made); and whether the
//! pages read were landed pages (the card wrote them) or pages of a buffer
//! guarded whole. Reads of card-owned buffers the card never changed are
//! counted apart: the CPU reads its own bytes there, which is harmless.
//! Reads made inside our replacement of the title's memcpy/memmove are
//! named by the title's call of it (`crate::landreads::Who::TitleCopy`).

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, RwLock};

/// What `VICTORY_CARD_CLASS` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Off,
    Census,
    Audit,
    On,
    Bare,
}

/// `0` or absent: off; `census`, `audit`, `1`. `None`: not one of those.
pub fn parse_mode(value: Option<&str>) -> Option<Mode> {
    Some(match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "0" | "off") => Mode::Off,
        Some("census") => Mode::Census,
        Some("audit") => Mode::Audit,
        Some("1" | "on") => Mode::On,
        Some("bare") => Mode::Bare,
        Some(_) => return None,
    })
}

/// The switch, read once.
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let value = std::env::var("VICTORY_CARD_CLASS").ok();
        parse_mode(value.as_deref()).unwrap_or_else(|| {
            tracing::warn!("VICTORY_CARD_CLASS={}: neither 0, census, audit, 1 nor bare; off", value.unwrap_or_default());
            Mode::Off
        })
    })
}

/// Whether the detours are asked for.
pub fn asked() -> bool {
    mode() != Mode::Off
}

/// The detours are in place: the classes are known from here on.
static READY: AtomicBool = AtomicBool::new(false);

/// Whether the books are kept (asked, and the title's calls reach us).
#[inline]
pub(crate) fn counting() -> bool {
    READY.load(Relaxed)
}

/// Whether the bytes moved are counted by class (`census` and `audit`; not
/// `1` or `bare`, whose time is what is measured).
#[inline]
pub(crate) fn census() -> bool {
    counting() && matches!(mode(), Mode::Census | Mode::Audit)
}

/// Whether reads are looked for (`audit` only; asked: the landing guard is
/// set up before the detours are known placed). `1` has none of the audit's
/// machinery: no landing guard, no buffers guarded in turn, no count of our
/// steps' reads, no line of reads by instruction.
pub(crate) fn audits() -> bool {
    mode() == Mode::Audit
}

/// Whether `crate::cardall`'s rule runs with the classes (`1`, `bare`): it
/// owns the card-owned buffers. (Without the detours in place no buffer has a
/// record, and it owns nothing.)
pub(crate) fn drives() -> bool {
    matches!(mode(), Mode::On | Mode::Bare)
}

/// Whether what the rule owns is read-protected (`1`): every page guarded,
/// a buffer fetched whole at its first CPU read. Not with `bare` (for
/// measurement only, unsafe: the CPU may read older bytes than the card's).
pub(crate) fn protects() -> bool {
    mode() == Mode::On
}

/// The classes, and the bytes in no record.
pub(crate) const CARD: usize = 0;
pub(crate) const READBACK: usize = 1;
pub(crate) const CPU: usize = 2;
pub(crate) const OTHER: usize = 3;
pub(crate) const NONE: usize = 4;
const CLASSES: usize = 5;

/// Why a buffer is in its class, as decided at its creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Why {
    CardOwned = 0,
    Readback = 1,
    CpuWritten = 2,
    /// A texture's flags (`mem_flags & 0x1f80 == 0x980`).
    Texture = 3,
    /// Its memory was given, not allocated by the creation.
    Borrowed = 4,
    /// The card writes it, a ring member.
    Ring = 5,
    /// The card writes it, a CPU kind other than the write-combined heap's.
    CpuKind = 6,
    /// The card writes it, its memory not seen write-combined.
    NotWriteCombined = 7,
    /// Card-owned by the rule, made at a site whose buffers the CPU read
    /// (`VICTORY_CARD_CLASS_READ_SITES`, or one read in this run): readback.
    ReadSite = 8,
}
const WHYS: usize = 9;
const WHY_NAMES: [&str; WHYS] = [
    "card-owned",
    "readback",
    "CPU-written",
    "textures",
    "memory not allocated by the creation",
    "ring members",
    "another CPU kind",
    "not write-combined",
    "readback by their creation site",
];

impl Why {
    pub(crate) fn class(self) -> usize {
        match self {
            Why::CardOwned => CARD,
            Why::Readback | Why::ReadSite => READBACK,
            Why::CpuWritten => CPU,
            _ => OTHER,
        }
    }
}

/// What the title's creation call says of a buffer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Made {
    pub(crate) bind: u16,
    pub(crate) mem_flags: u16,
    /// The creation allocated its memory.
    pub(crate) allocates: bool,
    /// Made inside `gbuf_ring_fill`.
    pub(crate) ring: bool,
    /// Its memory lies in write-combined title memory.
    pub(crate) write_combined: bool,
    /// The return address of the title's call that made it (0: not known).
    pub(crate) site: usize,
}

/// The class's rule (after larp's `wcheap::registering`).
pub(crate) fn decide(m: &Made) -> Why {
    if m.mem_flags & 0x1f80 == 0x980 {
        return Why::Texture;
    }
    if !m.allocates {
        return Why::Borrowed;
    }
    let readback_mark = (m.mem_flags >> 3) & 2 != 0;
    if m.bind & 0x80 != 0 && readback_mark {
        return Why::Readback;
    }
    let card_writes = m.bind & 0x80 != 0 || m.bind == 0x104 || m.bind == 0x108;
    if !card_writes {
        return Why::CpuWritten;
    }
    if m.ring {
        Why::Ring
    } else if m.mem_flags & 3 > 1 {
        Why::CpuKind
    } else if !m.write_combined {
        Why::NotWriteCombined
    } else if readback_mark {
        // (A copy destination with the mark: the title reads it.)
        Why::Readback
    } else {
        Why::CardOwned
    }
}

/// A buffer the title made.
struct Rec {
    end: u64,
    /// Its class now ([`CARD`] until read on the CPU with `1`, then
    /// [`READBACK`]).
    class: AtomicU8,
    /// Bytes landed into it since the guards last turned.
    landed: AtomicU64,
    /// Bytes landed into it that changed title memory since it was made
    /// (`audit`, `1`): whether the card wrote it.
    card: AtomicU64,
    bind: u16,
    mem_flags: u16,
    why: u8,
    /// The return address of the title's call that made it.
    site: usize,
}

/// The buffers alive, by their memory's start; none overlap (a creation over
/// another's memory ends the other's record).
static RECORDS: RwLock<BTreeMap<u64, Rec>> = RwLock::new(BTreeMap::new());

/// Alive, by class: buffers and bytes.
static ALIVE: [[AtomicU64; 2]; CLASSES] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; CLASSES];
/// Made since the start, by why: buffers and bytes.
static MADE: [[AtomicU64; 2]; WHYS] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; WHYS];
/// Creations with no memory or size, releases with no record.
static ODD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const ODD_EMPTY: usize = 0;
const ODD_RELEASED: usize = 1;
const ODD_OVER: usize = 2;

fn records_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<u64, Rec>> {
    RECORDS.read().unwrap_or_else(|e| e.into_inner())
}

fn records_write() -> std::sync::RwLockWriteGuard<'static, BTreeMap<u64, Rec>> {
    RECORDS.write().unwrap_or_else(|e| e.into_inner())
}

fn alive(class: usize, bytes: u64, add: bool) {
    let [n, b] = &ALIVE[class];
    if add {
        n.fetch_add(1, Relaxed);
        b.fetch_add(bytes, Relaxed);
    } else {
        n.fetch_sub(1, Relaxed);
        b.fetch_sub(bytes, Relaxed);
    }
}

/// Takes the records over `[start, end)` out (with the map held).
fn take_over(map: &mut BTreeMap<u64, Rec>, start: u64, end: u64) -> usize {
    let over: Vec<u64> = map.range(..end).rev().take_while(|(_, r)| r.end > start).map(|(&s, _)| s).collect();
    for s in &over {
        if let Some(r) = map.remove(s) {
            alive(usize::from(r.class.load(Relaxed)), r.end - s, false);
        }
    }
    over.len()
}

/// The title made a buffer of `len` bytes at `start`.
pub(crate) fn created(start: u64, len: u64, made: Made) -> Why {
    let mut why = decide(&made);
    if why == Why::CardOwned && read_site(&made, len) {
        why = Why::ReadSite;
    }
    MADE[why as usize][0].fetch_add(1, Relaxed);
    MADE[why as usize][1].fetch_add(len, Relaxed);
    if start == 0 || len == 0 {
        ODD[ODD_EMPTY].fetch_add(1, Relaxed);
        return why;
    }
    // Memory the creation did not allocate may lie inside another buffer
    // (a view of it) and is never given back through `gbuf_release_parts`:
    // no record (its bytes count as in the record around them, or in none).
    if !made.allocates {
        return why;
    }
    let class = why.class();
    {
        let mut map = records_write();
        let over = take_over(&mut map, start, start + len);
        if over > 0 {
            ODD[ODD_OVER].fetch_add(over as u64, Relaxed);
        }
        let rec = Rec {
            end: start + len,
            class: AtomicU8::new(class as u8),
            landed: AtomicU64::new(0),
            card: AtomicU64::new(0),
            bind: made.bind,
            mem_flags: made.mem_flags,
            why: why as u8,
            site: made.site,
        };
        map.insert(start, rec);
        alive(class, len, true);
    }
    // (Out of the records' lock: the rule's lock is taken before it, by the
    // rule.)
    if drives() {
        let n = crate::cardall::class_made(start, start + len, class == CARD);
        if n > 0 {
            CLASS_MADE[usize::from(class != CARD)].fetch_add(n, Relaxed);
        }
    }
    why
}

/// With `1`, stretches of the rule's changed by a creation: made undecided
/// again under a card-owned buffer, given back under another.
static CLASS_MADE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Of `[from, to)`, the whole pages of card-owned buffers (in order, apart):
/// what `crate::cardall`'s rule may own with `1`.
pub(crate) fn card_owned_pages(from: u64, to: u64) -> Vec<(u64, u64)> {
    let (lo, hi) = (from.next_multiple_of(0x1000), to & !0xfff);
    if lo >= hi {
        return Vec::new();
    }
    let map = records_read();
    let mut out: Vec<(u64, u64)> = map
        .range(..hi)
        .rev()
        .take_while(|(_, r)| r.end > lo)
        .filter(|(_, r)| usize::from(r.class.load(Relaxed)) == CARD)
        .map(|(&s, r)| (s.next_multiple_of(0x1000).max(lo), (r.end & !0xfff).min(hi)))
        .filter(|(a, b)| a < b)
        .collect();
    out.reverse();
    out
}

/// The buffer whose memory holds `at`: its first address and its end.
pub(crate) fn buffer_at(at: u64) -> Option<(u64, u64)> {
    let map = records_read();
    map.range(..=at).next_back().filter(|(_, r)| r.end > at).map(|(&s, r)| (s, r.end))
}

/// `VICTORY_CARD_CLASS_READ_SITES`: creation sites as title offsets (`hex`,
/// `0xhex` or `title+0xhex`, apart by commas).
pub(crate) fn parse_sites(text: &str) -> Vec<usize> {
    text.split([',', ';', ' '])
        .filter_map(|t| {
            let t = t.trim();
            let t = t.strip_prefix("title+").unwrap_or(t);
            let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
            (!t.is_empty()).then(|| usize::from_str_radix(t, 16).ok()).flatten()
        })
        .collect()
}

/// The sites `VICTORY_CARD_CLASS_READ_SITES` names, read once.
fn read_sites() -> &'static [usize] {
    static SITES: OnceLock<Vec<usize>> = OnceLock::new();
    SITES.get_or_init(|| {
        let sites = parse_sites(&std::env::var("VICTORY_CARD_CLASS_READ_SITES").unwrap_or_default());
        if !sites.is_empty() {
            let named: Vec<String> = sites.iter().map(|s| format!("title+{s:#x}")).collect();
            tracing::info!(
                "card classes: buffers made at these sites are readback from the first frame (VICTORY_CARD_CLASS_READ_SITES): {}",
                named.join(", ")
            );
        }
        sites
    })
}

/// Sites learned in this run, from buffers the CPU read: the title offset
/// of the return address, the bind, the memory flags, the bytes.
static LEARNED: RwLock<Vec<(usize, u16, u16, u64)>> = RwLock::new(Vec::new());
static LEARNED_ANY: AtomicBool = AtomicBool::new(false);

/// Whether a creation site's buffers are readback: named by the switch, or
/// learned with these flags and this size.
fn site_reads(at: usize, bind: u16, mem_flags: u16, len: u64, named: &[usize], learned: &[(usize, u16, u16, u64)]) -> bool {
    named.contains(&at) || learned.contains(&(at, bind, mem_flags, len))
}

/// Whether the buffer `made` of `len` bytes is made at a read site.
fn read_site(made: &Made, len: u64) -> bool {
    let Some(at) = crate::landreads::title_offset(made.site) else {
        return false;
    };
    let named = read_sites();
    if named.is_empty() && !LEARNED_ANY.load(Relaxed) {
        return false;
    }
    let learned = LEARNED.read().unwrap_or_else(|e| e.into_inner());
    site_reads(at, made.bind, made.mem_flags, len, named, &learned)
}

/// The title gives the memory at `start` back.
pub(crate) fn released(start: u64) {
    let mut map = records_write();
    match map.remove(&start) {
        Some(r) => alive(usize::from(r.class.load(Relaxed)), r.end - start, false),
        None => {
            ODD[ODD_RELEASED].fetch_add(1, Relaxed);
        }
    }
}

/// Of `[at, at + len)`, the bytes in each class and in no record.
pub(crate) fn split(at: u64, len: u64) -> [u64; CLASSES] {
    let mut out = [0u64; CLASSES];
    let end = at.saturating_add(len);
    let map = records_read();
    let mut covered = 0;
    for (&start, r) in map.range(..end).rev() {
        if r.end <= at {
            break;
        }
        let n = r.end.min(end) - start.max(at);
        out[usize::from(r.class.load(Relaxed))] += n;
        covered += n;
    }
    out[NONE] = len - covered.min(len);
    out
}

/// The class of most of the 4 KiB page at `page` ([`NONE`]: no record).
pub(crate) fn class_at(page: u64) -> usize {
    let s = split(page & !0xfff, 0x1000);
    (0..CLASSES).max_by_key(|&c| (s[c], CLASSES - c)).unwrap_or(NONE)
}

/// What is counted: the title memory copies (refreshes, the steps' copies and
/// fills); the bytes compared after submissions, of copies in the card's
/// memory (on the card: what `1` leaves out) and of copies in the PC's
/// (snapshotted and compared on the CPU: `1` does not touch them); the
/// bytes fetched back from the card; the bytes landed that changed title
/// memory.
pub(crate) const COPIES: usize = 0;
pub(crate) const COMPARED: usize = 1;
pub(crate) const COMPARED_CPU: usize = 2;
pub(crate) const FETCHED: usize = 3;
pub(crate) const LANDED: usize = 4;
const KINDS: usize = 5;
const KIND_NAMES: [&str; KINDS] = [
    "title memory copies",
    "compared, copies in the card's memory",
    "compared, copies in the PC's memory",
    "fetched back",
    "landed (changed title memory)",
];

static MOVED: [[AtomicU64; CLASSES]; KINDS] = [const { [const { AtomicU64::new(0) }; CLASSES] }; KINDS];

/// `len` bytes at title address `at` were moved as `kind`.
#[inline]
pub(crate) fn moved(kind: usize, at: usize, len: usize) {
    if census() && len > 0 {
        moved_part(kind, at, len, len as u64);
    }
}

/// `bytes` of `[at, at + len)` were moved as `kind` (where in it is not
/// known: shared out by the classes' bytes in it).
pub(crate) fn moved_part(kind: usize, at: usize, len: usize, bytes: u64) {
    if !census() || len == 0 || bytes == 0 {
        return;
    }
    let s = split(at as u64, len as u64);
    let total: u64 = s.iter().sum();
    let mut left = bytes;
    let last = (0..CLASSES).rev().find(|&c| s[c] > 0).unwrap_or(NONE);
    for c in 0..CLASSES {
        if s[c] == 0 {
            continue;
        }
        let n = if c == last { left } else { (u128::from(bytes) * u128::from(s[c]) / u128::from(total.max(1))) as u64 };
        let n = n.min(left);
        left -= n;
        MOVED[kind][c].fetch_add(n, Relaxed);
    }
    // (Per buffer: what the card wrote of it, the bytes landed that changed
    // title memory, for the lines of reads; and the card-owned buffers'
    // landed bytes, for the guards' turns.)
    if kind == LANDED && total > s[NONE] && audits() {
        let map = records_read();
        let (from, end) = (at as u64, (at + len) as u64);
        for (&start, r) in map.range(..end).rev().take_while(|(_, r)| r.end > from) {
            let share = (r.end.min(end) - start.max(from)).min(bytes);
            r.card.fetch_add(share, Relaxed);
            if usize::from(r.class.load(Relaxed)) == CARD {
                r.landed.fetch_add(share, Relaxed);
            }
        }
    }
}

/// The bytes of `title` and `now` that differ, by dword.
pub(crate) fn changed_bytes(title: &[u8], now: &[u8]) -> u64 {
    let n = title.len().min(now.len());
    let words = title[..n].chunks(4).zip(now[..n].chunks(4)).filter(|(a, b)| a != b).count();
    (words * 4).min(n) as u64
}

// The title's calls (`victory_loader::title_buffers`).

/// The functions detoured, in the loader's names.
pub const HOOKS: [&str; 8] = [
    "gbuf_create_resource",
    "gbuf_ring_fill",
    "tex_lock",
    "gbuf_ring_lock_write",
    "tex_unlock",
    "gbuf_release_parts",
    "descriptor_table_fill",
    "cctx_descriptor_table_fill",
];
const CREATE: usize = 0;
const RING_FILL: usize = 1;
const LOCK: usize = 2;
const RING_LOCK: usize = 3;
const UNLOCK: usize = 4;
const RELEASE: usize = 5;
const FILL: usize = 6;
const FILL_COMPUTE: usize = 7;

/// The trampolines: the title's functions as they were.
static ORIGINALS: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

type Title = unsafe extern "system" fn(usize, usize, usize, usize) -> usize;

/// The title's own function `i`.
///
/// # Safety
/// Its trampoline is set ([`hooked`] before any detour runs).
#[inline]
unsafe fn title(i: usize) -> Title {
    // SAFETY: set to a trampoline of that signature before the title runs.
    unsafe { std::mem::transmute::<usize, Title>(ORIGINALS[i].load(Relaxed)) }
}

/// A value of `T` at `at` (title memory, any alignment).
///
/// # Safety
/// `at` is readable for `T`.
unsafe fn get<T: Copy>(at: usize) -> T {
    // SAFETY: the caller's.
    unsafe { (at as *const T).read_unaligned() }
}

thread_local! {
    /// `gbuf_ring_fill` calls open on this thread.
    static RING_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// The functions of ours, by the loader's names.
pub fn ours() -> [(&'static str, usize); 8] {
    let f: [Title; 8] = [create, ring_fill, lock, ring_lock, unlock, release, fill, fill_compute];
    std::array::from_fn(|i| (HOOKS[i], f[i] as usize))
}

/// The detours are in place: `trampolines` by name. Every one is needed;
/// else the books stay shut.
pub fn hooked(trampolines: &[(&str, usize)]) -> Result<(), String> {
    for (i, name) in HOOKS.iter().enumerate() {
        let Some(&(_, t)) = trampolines.iter().find(|(n, _)| n == name).filter(|(_, t)| *t != 0) else {
            return Err(format!("no trampoline for {name}"));
        };
        ORIGINALS[i].store(t, Relaxed);
    }
    READY.store(true, Relaxed);
    TABLES_COUNTED.store(!drives(), Relaxed);
    let text = format!(
        "card classes (VICTORY_CARD_CLASS={}): buffers are classed at the title's creation call; {}",
        match mode() {
            Mode::Census => "census",
            Mode::Audit => "audit",
            Mode::On => "1",
            Mode::Bare => "bare",
            Mode::Off => "0",
        },
        match mode() {
            Mode::On => {
                "card-owned buffers' shader writes stay on the card (not snapshotted, compared, fetched or landed), each such buffer \
                 read-guarded whole and fetched whole at its first CPU read (the rule of VICTORY_CARD_OWNS_ALL); no census, no \
                 audit"
            }
            Mode::Bare => {
                "UNSAFE, FOR MEASUREMENT ONLY: card-owned buffers' shader writes stay on the card (not snapshotted, compared, \
                 fetched or landed) with NO read protection: no guard, no fetch for a read of the CPU's or a step of ours; what \
                 the CPU reads there may be older than the card's bytes; no census, no audit"
            }
            Mode::Audit => "counted, CPU reads of them looked for; nothing else changes",
            _ => "counted only; nothing changes",
        }
    );
    if mode() == Mode::Bare {
        tracing::warn!("{text}");
    } else {
        tracing::info!("{text}");
    }
    Ok(())
}

/// `gbuf_create_resource(buf, init) -> byte`. The buffer: +8 the count
/// (dword), +0xC the stride (low 12 bits), +0xE the bind, +0x10 the memory
/// flags, +0x18 the memory. `init`: +0 a source, +0x10 memory to make the
/// buffer at (after larp's `apps/larp/src/pieces.rs`).
extern "system" fn create(buf: usize, init: usize, c: usize, d: usize) -> usize {
    // SAFETY: the buffer the title passes, alive for the call, its fields
    // set before; `init` null or its initial data.
    let (bind, mem_flags, allocates) =
        unsafe { (get::<u16>(buf + 0xe), get::<u16>(buf + 0x10), init == 0 || get::<u64>(init + 0x10) == 0) };
    let ring = RING_DEPTH.with(Cell::get) > 0;
    // The creation site: the return address into the title's caller (the
    // first frame in the title's image; the gate jumps here, it calls
    // nothing). Only that one: the title's frames above it have no unwind
    // data the system knows.
    let mut frames: [*mut core::ffi::c_void; 3] = [std::ptr::null_mut(); 3];
    // SAFETY: room for the frames asked for.
    let n = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(0, 3, frames.as_mut_ptr(), std::ptr::null_mut())
    };
    let site = frames[..usize::from(n).min(3)].iter().map(|&f| f as usize).find(|&f| crate::landreads::title_offset(f).is_some()).unwrap_or(0);
    // SAFETY: the title's function, with its own arguments.
    let ok = unsafe { title(CREATE)(buf, init, c, d) };
    if ok as u8 != 0 {
        // SAFETY: as above; the creation set the memory.
        let (memory, count, stride) = unsafe { (get::<u64>(buf + 0x18), get::<u32>(buf + 8), get::<u16>(buf + 0xc) & 0xfff) };
        let len = u64::from(count) * u64::from(stride);
        let write_combined = memory != 0 && crate::watch::write_combined(memory as usize, (memory + len.max(1)) as usize);
        created(memory, len, Made { bind, mem_flags, allocates, ring, write_combined, site });
    }
    ok
}

/// `gbuf_ring_fill(ring, flags, factory) -> byte`: the buffers made inside
/// are ring members.
extern "system" fn ring_fill(a: usize, b: usize, c: usize, d: usize) -> usize {
    RING_DEPTH.with(|r| r.set(r.get() + 1));
    // SAFETY: the title's function, with its own arguments.
    let ok = unsafe { title(RING_FILL)(a, b, c, d) };
    RING_DEPTH.with(|r| r.set(r.get().saturating_sub(1)));
    ok
}

/// Locks and unlocks since the last line: locks, ring write locks; write
/// unlocks by the class of what they unlock, and their bytes.
static LOCKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static UNLOCKS: [[AtomicU64; 2]; CLASSES] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; CLASSES];

/// `tex_lock(lock) -> byte`.
extern "system" fn lock(a: usize, b: usize, c: usize, d: usize) -> usize {
    LOCKS[0].fetch_add(1, Relaxed);
    // SAFETY: the title's function, with its own arguments.
    unsafe { title(LOCK)(a, b, c, d) }
}

/// `gbuf_ring_lock_write(ring, lock) -> bool`.
extern "system" fn ring_lock(a: usize, b: usize, c: usize, d: usize) -> usize {
    LOCKS[1].fetch_add(1, Relaxed);
    // SAFETY: the title's function, with its own arguments.
    unsafe { title(RING_LOCK)(a, b, c, d) }
}

/// `tex_unlock(lock)`: the lock (64 bytes) +0 the pointer, +0x10 the
/// resource to unmap (0: the lock failed, nothing to do), +0x18 the size
/// (dword), +0x3C the mode (1 read, 2 write, 3 read-write, 4 discard, 5
/// no-overwrite).
extern "system" fn unlock(lock: usize, b: usize, c: usize, d: usize) -> usize {
    if lock != 0 && census() {
        // SAFETY: the title's lock, alive for the call.
        let (pointer, unmap, size, mode) =
            unsafe { (get::<u64>(lock), get::<u64>(lock + 0x10), get::<u32>(lock + 0x18), get::<u8>(lock + 0x3c)) };
        if pointer != 0 && unmap != 0 && size > 0 && mode >= 2 {
            let s = split(pointer, u64::from(size));
            let class = (0..CLASSES).max_by_key(|&c| s[c]).unwrap_or(NONE);
            UNLOCKS[class][0].fetch_add(1, Relaxed);
            UNLOCKS[class][1].fetch_add(u64::from(size), Relaxed);
        }
    }
    // SAFETY: the title's function, with its own arguments.
    unsafe { title(UNLOCK)(lock, b, c, d) }
}

/// `gbuf_release_parts(parts)`: +0x18 the memory if the buffer owns it, else
/// 0. The record goes before the memory does.
extern "system" fn release(parts: usize, b: usize, c: usize, d: usize) -> usize {
    if parts != 0 {
        // SAFETY: the title's parts, alive for the call.
        let memory = unsafe { get::<u64>(parts + 0x18) };
        if memory != 0 {
            released(memory);
        }
    }
    // SAFETY: the title's function, with its own arguments.
    unsafe { title(RELEASE)(parts, b, c, d) }
}

/// Table fills and binds since the last line: fills (graphics, compute);
/// binds, those of a table filled since its last bind, those of a table bound
/// before and not filled since, those of a table never filled.
static FILLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static BINDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// By table address: whether it was filled since its last bind. In parts, by
/// the address, for the recording threads.
static TABLES: [Mutex<Option<HashMap<u64, bool>>>; 16] = [const { Mutex::new(None) }; 16];

fn tables_of(at: u64) -> std::sync::MutexGuard<'static, Option<HashMap<u64, bool>>> {
    TABLES[((at >> 6) as usize ^ (at >> 14) as usize) & 15].lock().unwrap_or_else(|e| e.into_inner())
}

/// A table at `table` was filled.
fn filled(compute: bool, table: u64) {
    FILLS[usize::from(compute)].fetch_add(1, Relaxed);
    if table != 0 && TABLES_COUNTED.load(Relaxed) {
        tables_of(table).get_or_insert_with(HashMap::new).insert(table, true);
    }
}

/// `descriptor_table_fill(block, layout, table)`.
extern "system" fn fill(a: usize, b: usize, table: usize, d: usize) -> usize {
    filled(false, table as u64);
    // SAFETY: the title's function, with its own arguments.
    unsafe { title(FILL)(a, b, table, d) }
}

/// `cctx_descriptor_table_fill_impl(block, layout, table)`.
extern "system" fn fill_compute(a: usize, b: usize, table: usize, d: usize) -> usize {
    filled(true, table as u64);
    // SAFETY: the title's function, with its own arguments.
    unsafe { title(FILL_COMPUTE)(a, b, table, d) }
}

/// A list of the title's binds the table at `table` (`crate::draw`).
#[inline]
pub(crate) fn table_bound(table: u64) {
    if TABLES_COUNTED.load(Relaxed) {
        bound(table);
    }
}

/// Whether binds are looked up against fills (`census`, `audit`: a lock a
/// bind; not with `1`, whose time is what is measured).
static TABLES_COUNTED: AtomicBool = AtomicBool::new(false);

fn bound(table: u64) {
    BINDS[0].fetch_add(1, Relaxed);
    let mut tables = tables_of(table);
    let which = match tables.get_or_insert_with(HashMap::new).get_mut(&table) {
        Some(fresh) if *fresh => {
            *fresh = false;
            1
        }
        Some(_) => 2,
        None => 3,
    };
    BINDS[which].fetch_add(1, Relaxed);
}

// Reads of card-owned memory (`audit`, `1`).

/// Since the last line: by class, sampled or guarded pages touched by the
/// title's CPU: reads, writes; touches by code of ours (not a refresh or a
/// landing); pages the landing guard sampled.
static TOUCHES: [[AtomicU64; 5]; CLASSES] = [const { [const { AtomicU64::new(0) }; 5] }; CLASSES];
/// Reads of a page the card wrote (a landed page, or a buffer landing ever
/// changed).
const T_READS: usize = 0;
const T_WRITES: usize = 1;
const T_OURS: usize = 2;
const T_ARMED: usize = 3;
/// Reads of a buffer the card never changed a byte of since it was made:
/// the CPU reads its own bytes; harmless, not held against the class.
const T_UNWRITTEN: usize = 4;
/// Steps of ours on the CPU that read card-owned memory, and their bytes.
static STEPS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The landing guard armed these pages.
pub(crate) fn armed(pages: &[usize]) {
    if !counting() || !audits() {
        return;
    }
    for &p in pages {
        TOUCHES[class_at(p as u64)][T_ARMED].fetch_add(1, Relaxed);
    }
}

/// The guards of `crate::landreads` saw these touches (its samples' and its
/// guarded ranges').
pub(crate) fn touched(events: &[crate::landreads::Event]) {
    use crate::landreads::Who;
    if !counting() || !audits() || events.is_empty() {
        return;
    }
    for e in events {
        let class = class_at(e.page as u64);
        let which = match (e.who, e.write) {
            (Who::Refresh | Who::Landing, _) => continue,
            (Who::Ours, _) => T_OURS,
            (_, true) => T_WRITES,
            (_, false) => T_READS,
        };
        // (A read of a card-owned buffer the card never wrote reads what the
        // CPU wrote: harmless.)
        let wrote = e.copy != 0 || card_wrote(e.page as u64);
        let which = if class == CARD && which == T_READS && !wrote { T_UNWRITTEN } else { which };
        TOUCHES[class][which].fetch_add(1, Relaxed);
        if class == CARD && matches!(which, T_READS | T_UNWRITTEN) {
            let new = note_read(e.rip, e.who as u8, e.page as u64, e.copy != 0, wrote);
            if new && wrote {
                static SAID: AtomicU64 = AtomicU64::new(0);
                if SAID.fetch_add(1, Relaxed) < 32 {
                    tracing::warn!(
                        "card classes: the CPU read a card-owned buffer (VICTORY_CARD_CLASS): page {:#x} ({}), {}, thread {} ({}), \
                         instruction {}",
                        e.page,
                        if e.copy != 0 { "a landed page" } else { "a page of a buffer guarded whole" },
                        e.who.name(),
                        e.tid,
                        crate::landreads::thread_name(e.tid),
                        crate::landreads::place(e.rip),
                    );
                }
            }
        }
    }
}

/// What one instruction read of card-owned memory, since the start: reads,
/// of them on landed pages (the card wrote the page) and on pages of buffers
/// guarded whole; the buffers, by their first address.
#[derive(Default)]
struct SiteReads {
    reads: u64,
    /// Of them, reads of pages or buffers the card wrote.
    wrote: u64,
    landed_pages: u64,
    whole_pages: u64,
    buffers: HashMap<u64, Seen>,
}

/// A buffer an instruction read, as it was at the last read.
#[derive(Clone, Copy)]
struct Seen {
    len: u64,
    bind: u16,
    mem_flags: u16,
    why: u8,
    site: usize,
    /// Bytes the card wrote of it since it was made (landed, changing title memory).
    card: u64,
    reads: u64,
}

/// Reads of card-owned buffers by instruction (and who), within their room.
static SITES: Mutex<Option<HashMap<(usize, u8), SiteReads>>> = Mutex::new(None);
const SITES_MOST: usize = 256;
const BUFFERS_MOST: usize = 64;

/// Instruction `rip` (of `who`) read `page` of a buffer (`landed`: a page
/// a landing put bytes into, the card's). Whether the instruction is new.
fn note_read(rip: usize, who: u8, page: u64, landed: bool, wrote: bool) -> bool {
    let seen = {
        let map = records_read();
        map.range(..=page).next_back().filter(|(_, r)| r.end > page).map(|(&s, r)| {
            (
                s,
                Seen {
                    len: r.end - s,
                    bind: r.bind,
                    mem_flags: r.mem_flags,
                    why: r.why,
                    site: r.site,
                    card: r.card.load(Relaxed),
                    reads: 0,
                },
            )
        })
    };
    let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    let sites = sites.get_or_insert_with(HashMap::new);
    let new = !sites.contains_key(&(rip, who));
    if new && sites.len() >= SITES_MOST {
        return false;
    }
    let at = sites.entry((rip, who)).or_default();
    at.reads += 1;
    at.wrote += u64::from(wrote);
    if landed {
        at.landed_pages += 1;
    } else {
        at.whole_pages += 1;
    }
    if let Some((start, now)) = seen
        && (at.buffers.len() < BUFFERS_MOST || at.buffers.contains_key(&start))
    {
        let b = at.buffers.entry(start).or_insert(now);
        let reads = b.reads + 1;
        *b = Seen { reads, ..now };
    }
    new
}

/// Steps of ours on the CPU read `[at, at + len)` (what they are: `what`):
/// counted if that is card-owned memory (`audit`).
pub(crate) fn step_reads(what: &'static str, at: usize, len: usize) {
    if !counting() || len == 0 {
        return;
    }
    let s = split(at as u64, len as u64);
    if s[CARD] == 0 {
        return;
    }
    STEPS[0].fetch_add(1, Relaxed);
    STEPS[1].fetch_add(s[CARD], Relaxed);
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Relaxed) < 24 {
        tracing::warn!(
            "card classes: a step of ours on the CPU reads card-owned memory (VICTORY_CARD_CLASS): {what} reads {at:#x}+{len:#x}, \
             {} bytes of it card-owned{}",
            s[CARD],
            if drives() { "; what the rule owns there is fetched first" } else { "" }
        );
    }
}

/// With `1`: the reads that waited for the card's bytes (in time, late:
/// the read went on with the older bytes), microseconds waited in all, the
/// longest wait (since the last line).
static STALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static STALL_MOST: AtomicU64 = AtomicU64::new(0);

/// With `1`, from the fault handler (`crate::cardall::read_fault`): a read
/// of the title's waited `waited` for the card's bytes. No allocation.
pub(crate) fn read_stall(waited: std::time::Duration, in_time: bool) {
    let us = waited.as_micros() as u64;
    STALLS[usize::from(!in_time)].fetch_add(1, Relaxed);
    STALLS[2].fetch_add(us, Relaxed);
    STALL_MOST.fetch_max(us, Relaxed);
}

/// Whether the card ever changed a byte of the buffer holding `page`
/// (landed into it since it was made).
fn card_wrote(page: u64) -> bool {
    let map = records_read();
    map.range(..=page).next_back().is_some_and(|(_, r)| r.end > page && r.card.load(Relaxed) > 0)
}

/// With `1`, since the last line: reads whose fetch put nothing into title
/// memory (the card had changed nothing there): no class changed.
static UNCHANGED: AtomicU64 = AtomicU64::new(0);

/// With `1`, since the last line: buffers made readback by a read, their
/// bytes; since the start: the same, and buffers made readback by their site.
static DECLASSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static DECLASSED_ALL: AtomicU64 = AtomicU64::new(0);

/// With `1` (`crate::cardall`, after the fetch): `[from, to)` was read on the
/// CPU by `who` at `site` and what the card held of it is in title memory
/// (`fetched`; else it comes whole with the next submission). The card-owned
/// buffers there are readback from now on, and their creation sites with
/// their flags and size.
pub(crate) fn read_given(from: u64, to: u64, who: u8, site: usize, put: Option<u64>) {
    let fetched = put.is_some();
    // The fetch put nothing into title memory: the card had not changed a
    // byte of what was read (the title's CPU wrote it all). Such a read is
    // harmless: the buffer keeps its class and its site teaches nothing; the
    // memory read goes the old way from now on (`crate::cardall` keeps it).
    // A step of ours (who: ours, no instruction) that read it is different:
    // it reads the buffer on the CPU every time the title asks for that
    // step, and each new buffer of its creation site would cost a fetch and
    // a wait in the submission; the site is learned all the same (its later
    // buffers start readback), the buffer read keeps its class.
    let step = site == 0 && who == crate::landreads::Who::Ours as u8;
    if put == Some(0) {
        let starts: Vec<(u64, u64, u16, u16, usize)> = {
            let map = records_read();
            map.range(..to).rev().take_while(|(_, r)| r.end > from).map(|(&s, r)| (s, r.end, r.bind, r.mem_flags, r.site)).collect()
        };
        for (start, end, bind, mem_flags, made_at) in starts {
            UNCHANGED.fetch_add(1, Relaxed);
            TOUCHES[CARD][T_UNWRITTEN].fetch_add(1, Relaxed);
            note_read(site, who, start, false, false);
            if step {
                learn(made_at, bind, mem_flags, end - start);
            }
        }
        return;
    }
    let made: Vec<(u64, u64, u16, u16, usize, u64)> = {
        let map = records_read();
        map.range(..to)
            .rev()
            .take_while(|(_, r)| r.end > from)
            .filter(|(_, r)| r.class.compare_exchange(CARD as u8, READBACK as u8, Relaxed, Relaxed).is_ok())
            .map(|(&s, r)| {
                // (What the fetch changed counts as the card's, at most the
                // buffer's size: a unit is one buffer as a rule.)
                let card = r.card.fetch_add(put.unwrap_or(0).min(r.end - s), Relaxed) + put.unwrap_or(0).min(r.end - s);
                (s, r.end, r.bind, r.mem_flags, r.site, card)
            })
            .collect()
    };
    for &(start, end, bind, mem_flags, made_at, card) in &made {
        let len = end - start;
        alive(CARD, len, false);
        alive(READBACK, len, true);
        // What else the rule owns of it (a step's read gives back the 64 KiB
        // units it met only) goes back too, fetched whole with the next
        // submission: readback buffers come back by their declared ranges.
        let n = crate::cardall::class_made(start, end, false);
        if n > 0 {
            CLASS_MADE[1].fetch_add(n, Relaxed);
        }
        DECLASSED[0].fetch_add(1, Relaxed);
        DECLASSED[1].fetch_add(len, Relaxed);
        DECLASSED_ALL.fetch_add(1, Relaxed);
        TOUCHES[CARD][T_READS].fetch_add(1, Relaxed);
        learn(made_at, bind, mem_flags, len);
        note_read(site, who, start, false, true);
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Relaxed) < 24 {
            tracing::warn!(
                "card classes: the CPU read a card-owned buffer (VICTORY_CARD_CLASS=1): {start:#x}+{len:#x}, bind {bind:#x}, memory \
                 flags {mem_flags:#x}, made at {}, the card wrote {:.2} MB of it since; read by {} at {}; {}; readback from now on, \
                 and buffers made at that site with these flags and size start readback (VICTORY_CARD_CLASS_READ_SITES={})",
                crate::landreads::place(made_at),
                card as f64 / (1 << 20) as f64,
                crate::landreads::Who::from_u8(who).map_or("?", |w| w.name()),
                if site == 0 { "a step of ours".to_string() } else { crate::landreads::place(site) },
                if fetched { "fetched whole from the card before the read went on" } else { "fetched whole with the next submission" },
                crate::landreads::title_offset(made_at).map_or_else(|| "?".to_string(), |at| format!("{at:#x}")),
            );
        }
    }
}

/// Buffers made at `made_at` (a return address) with these flags and size
/// start readback from now on.
fn learn(made_at: usize, bind: u16, mem_flags: u16, len: u64) {
    if let Some(at) = crate::landreads::title_offset(made_at) {
        let mut learned = LEARNED.write().unwrap_or_else(|e| e.into_inner());
        if !learned.contains(&(at, bind, mem_flags, len)) {
            learned.push((at, bind, mem_flags, len));
            LEARNED_ANY.store(true, Relaxed);
        }
    }
}

/// A declaration (new to its list) left `bytes` on the card.
pub(crate) fn left(bytes: u64) {
    LEFT[0].fetch_add(1, Relaxed);
    LEFT[1].fetch_add(bytes, Relaxed);
}

/// With `1`, since the last line: declarations cut, bytes left on the card.
static LEFT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

// The guards of whole buffers, in turn (`audit`, `1`).

/// Card-owned buffers guarded whole at a time (`VICTORY_CARD_CLASS_GUARDS`,
/// 8; 0: none).
fn guards() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_CARD_CLASS_GUARDS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8).min(64))
}

/// The longest buffer guarded whole (64 MiB).
const GUARD_MOST: u64 = 64 << 20;
/// Frames between turns of the guards.
const TURN_FRAMES: u64 = 300;

/// The buffers guarded now.
static GUARDED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Once a frame (the title's present): every [`TURN_FRAMES`] the guards go
/// to the card-owned buffers that took the most landed bytes since.
pub(crate) fn frame() {
    // (With `1` the rule guards every card-owned buffer it owns: turning
    // guards of these would take its guards off.)
    if !counting() || !audits() || drives() || guards() == 0 {
        return;
    }
    // (Counted here: the title's frame number may stand or jump.)
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    if !FRAMES.fetch_add(1, Relaxed).is_multiple_of(TURN_FRAMES) {
        return;
    }
    let mut picked: Vec<(u64, u64, u64)> = {
        let map = records_read();
        map.iter()
            .filter(|(s, r)| usize::from(r.class.load(Relaxed)) == CARD && r.end - **s <= GUARD_MOST)
            .map(|(&s, r)| (r.landed.swap(0, Relaxed), s, r.end))
            .filter(|p| p.0 > 0)
            .collect()
    };
    picked.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    picked.truncate(guards());
    let mut guarded = GUARDED.lock().unwrap_or_else(|e| e.into_inner());
    for (from, to) in guarded.drain(..) {
        crate::landreads::unguard_range(from as usize, to as usize);
    }
    for (_, from, to) in picked {
        crate::landreads::guard_range(from as usize, to as usize);
        guarded.push((from, to));
    }
}

/// How many pages a buffer guarded now holds, and buffers.
fn guarded_now() -> (usize, u64) {
    let guarded = GUARDED.lock().unwrap_or_else(|e| e.into_inner());
    (guarded.len(), guarded.iter().map(|g| (g.1 - g.0) >> 12).sum())
}

// The line.

fn mb(v: f64) -> String {
    format!("{:.2}", v / (1u64 << 20) as f64)
}

/// The five figures of a count by class, per frame, in MB.
fn by_class(counts: &[u64; CLASSES], frames: f64) -> String {
    let v: Vec<String> = counts.iter().map(|&c| mb(c as f64 / frames)).collect();
    v.join(" / ")
}

/// The instructions that read card-owned buffers most (the first `most`),
/// each with the buffers it read most (the first `buffers`).
fn reading_sites(most: usize, buffers: usize) -> Vec<String> {
    let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sites) = sites.as_ref() else {
        return Vec::new();
    };
    let mut by: Vec<(&(usize, u8), &SiteReads)> = sites.iter().collect();
    by.sort_unstable_by_key(|s| std::cmp::Reverse(s.1.reads));
    by.iter()
        .take(most)
        .map(|((rip, who), at)| {
            let mut read: Vec<(&u64, &Seen)> = at.buffers.iter().collect();
            read.sort_unstable_by_key(|b| std::cmp::Reverse(b.1.reads));
            let sizes: u64 = at.buffers.values().map(|b| b.len).sum();
            let named: Vec<String> = read
                .iter()
                .take(buffers)
                .map(|(start, b)| {
                    format!(
                        "{start:#x}+{:#x} ({} KiB) bind {:#x} memory flags {:#x} ({}) made at {} (VICTORY_CARD_CLASS_READ_SITES={}), \
                         the card wrote {} of it ({:.2} MB landed into it, changing title memory, since made), read {}x",
                        b.len,
                        b.len >> 10,
                        b.bind,
                        b.mem_flags,
                        WHY_NAMES.get(usize::from(b.why)).copied().unwrap_or("?"),
                        if b.site == 0 { "?".to_string() } else { crate::landreads::place(b.site) },
                        crate::landreads::title_offset(b.site).map_or_else(|| "?".to_string(), |o| format!("{o:#x}")),
                        if b.card > 0 { "some" } else { "none: the CPU only" },
                        b.card as f64 / (1 << 20) as f64,
                        b.reads,
                    )
                })
                .collect();
            format!(
                "{} ({}): {} reads, {} of them of what the card wrote ({} of landed pages, {} of pages of buffers guarded whole) of \
                 {} buffers, {} KiB in all: {}",
                if *rip == 0 { "a step of ours".to_string() } else { crate::landreads::place(*rip) },
                crate::landreads::Who::from_u8(*who).map_or("?", |w| w.name()),
                at.reads,
                at.wrote,
                at.landed_pages,
                at.whole_pages,
                at.buffers.len(),
                sizes >> 10,
                named.join("; "),
            )
        })
        .collect()
}

/// The line, once in about 5 s (`frames`: the frame-rate line's, each
/// second).
pub(crate) fn log(frames: f64) {
    if !counting() {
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
    let alive: Vec<String> = (0..CLASSES - 1)
        .map(|c| {
            format!(
                "{} {} buffers {} MB",
                ["card-owned", "readback", "CPU-written", "other"][c],
                ALIVE[c][0].load(Relaxed),
                mb(ALIVE[c][1].load(Relaxed) as f64)
            )
        })
        .collect();
    let made: Vec<String> = (0..WHYS)
        .map(|w| format!("{} {} ({} MB)", WHY_NAMES[w], MADE[w][0].load(Relaxed), mb(MADE[w][1].load(Relaxed) as f64)))
        .collect();
    let per = |c: &AtomicU64| c.swap(0, Relaxed) as f64 / frames;
    if census() {
        census_line(frames, &alive, &made);
    }
    if audits() {
        audit_line(frames);
    }
    if drives() {
        rule_line(frames, &alive, &made, per(&LEFT[0]), per(&LEFT[1]));
    }
}

/// [`log`]'s line of the census (`census`, `audit`).
fn census_line(frames: f64, alive: &[String], made: &[String]) {
    let per = |c: &AtomicU64| c.swap(0, Relaxed) as f64 / frames;
    let moved_now: [[u64; CLASSES]; KINDS] = std::array::from_fn(|k| std::array::from_fn(|c| MOVED[k][c].swap(0, Relaxed)));
    let moved: Vec<String> = (0..KINDS).map(|k| format!("{} {}", KIND_NAMES[k], by_class(&moved_now[k], frames))).collect();
    let cpu_unlocks = (per(&UNLOCKS[CPU][0]), per(&UNLOCKS[CPU][1]));
    let other_unlocks: Vec<String> = [CARD, READBACK, OTHER, NONE]
        .iter()
        .map(|&c| format!("{:.1} ({} MB)", per(&UNLOCKS[c][0]), mb(per(&UNLOCKS[c][1]))))
        .collect();
    let (locks, ring_locks) = (per(&LOCKS[0]), per(&LOCKS[1]));
    let fills = [per(&FILLS[0]), per(&FILLS[1])];
    let binds: Vec<f64> = BINDS.iter().map(per).collect();
    tracing::info!(
        target: "victory_gpu::cardclass",
        "card classes, per frame (VICTORY_CARD_CLASS): alive: {}; made since the start: {}; odd: creations without memory {}, \
         releases of no record {}, records ended by a creation over them {}. Per frame in MB, card-owned / readback / CPU-written \
         / other / no record: {}. Write unlocks of CPU-written buffers {:.1} a frame, {} MB (of card-owned / readback / other / no \
         record: {}); locks {:.1}, ring write locks {:.1}. Table fills {:.1} (graphics {:.1}, compute {:.1}); table binds {:.1}: of \
         a table filled since its last bind {:.1}, bound before and not filled since {:.1}, never filled {:.1}",
        alive.join(", "),
        made.join(", "),
        ODD[ODD_EMPTY].load(Relaxed),
        ODD[ODD_RELEASED].load(Relaxed),
        ODD[ODD_OVER].load(Relaxed),
        moved.join("; "),
        cpu_unlocks.0,
        mb(cpu_unlocks.1),
        other_unlocks.join(" / "),
        locks,
        ring_locks,
        fills[0] + fills[1],
        fills[0],
        fills[1],
        binds[0],
        binds[1],
        binds[2],
        binds[3],
    );
}

/// [`log`]'s line of reads (`audit`).
fn audit_line(frames: f64) {
    let per = |c: &AtomicU64| c.swap(0, Relaxed) as f64 / frames;
    let t: Vec<[f64; 5]> = TOUCHES.iter().map(|c| std::array::from_fn(|i| c[i].swap(0, Relaxed) as f64)).collect();
    let reads: Vec<String> = (0..CLASSES).map(|c| format!("{:.0}", t[c][T_READS])).collect();
    let armed: Vec<String> = (0..CLASSES).map(|c| format!("{:.0}", t[c][T_ARMED])).collect();
    let sites = reading_sites(4, 4);
    let (guarded, pages) = guarded_now();
    let steps = [per(&STEPS[0]), per(&STEPS[1])];
    tracing::info!(
        target: "victory_gpu::cardclass",
        "card classes, reads (VICTORY_CARD_CLASS=audit), since the last line: CPU READS OF CARD-OWNED BUFFERS THE CARD WROTE {:.0} \
         (must be 0 for 1), of card-owned buffers the card never changed a byte of {:.0} (the CPU reads its own bytes: harmless); \
         reads by class card-owned / readback / CPU-written / other / no record {}; CPU writes of card-owned pages {:.0}, touches \
         by code of ours {:.0}; pages the landing guard sampled, by class, {}; card-owned buffers guarded whole in turn now \
         {guarded} ({pages} pages, VICTORY_CARD_CLASS_GUARDS={}); steps of ours on the CPU reading card-owned memory {:.2} a frame \
         ({} MB). What read card-owned buffers since the start, by instruction (the buffers it read, their creation site, whether \
         the card wrote them): {}",
        t[CARD][T_READS],
        t[CARD][T_UNWRITTEN],
        reads.join(" / "),
        t[CARD][T_WRITES],
        t[CARD][T_OURS],
        armed.join(" / "),
        guards(),
        steps[0],
        mb(steps[1]),
        if sites.is_empty() { "none".to_string() } else { sites.join(" | ") },
    );
}

/// [`log`]'s line of the rule (`1`, `bare`): what it leaves on the card,
/// what its read protection did and cost. No census and no audit run with
/// it: the bytes still compared, fetched and landed are in the host's and
/// `crate::cardall`'s lines.
fn rule_line(frames: f64, alive: &[String], made: &[String], left_decls: f64, left_bytes: f64) {
    let (owned, ranges) = crate::cardall::owned_now();
    let stalls: [u64; 3] = std::array::from_fn(|i| STALLS[i].swap(0, Relaxed));
    let most = STALL_MOST.swap(0, Relaxed);
    let declassed = [DECLASSED[0].swap(0, Relaxed), DECLASSED[1].swap(0, Relaxed)];
    let learned = LEARNED.read().unwrap_or_else(|e| e.into_inner()).clone();
    let learned_text: Vec<String> = learned
        .iter()
        .take(8)
        .map(|(at, bind, flags, len)| format!("title+{at:#x} bind {bind:#x} flags {flags:#x} {len:#x} bytes"))
        .collect();
    let class_made = [CLASS_MADE[0].swap(0, Relaxed), CLASS_MADE[1].swap(0, Relaxed)];
    let cost = crate::landreads::fault_cost();
    let sites = reading_sites(4, 2);
    tracing::info!(
        target: "victory_gpu::cardclass",
        "card classes, the rule (VICTORY_CARD_CLASS={}, by the rule of VICTORY_CARD_OWNS_ALL; no census, no audit): alive: {}; \
         made since the start: {}. Per frame: declared shader writes of card-owned buffers not snapshotted, compared on the \
         card, fetched or landed {} MB in {:.1} declarations (each list once); owned now {} MB in {ranges} stretches ({}). Cost \
         of the read guard, per frame: guard faults handled {:.1} ({:.3} ms in the fault handler, waits for the card's bytes \
         included), guards set {:.1} times (each a change of protection; refreshes' openings and guards set again are in \
         VICTORY_CARD_OWNS_ALL's line of its own work). Since the last line: reads that waited for the card's bytes {} ({} in \
         time, {} late: the read went on with older bytes), waited {:.2} ms in all, the longest {:.2} ms; reads whose fetch found \
         nothing the card had changed {} (no class changed; that memory goes the old way from then on); buffers made readback \
         by a read {} ({} MB), {} since the start; creation sites that start readback: {} named \
         (VICTORY_CARD_CLASS_READ_SITES), {} learned{}; buffers made readback by their site since the start {}; creations over \
         the rule's stretches: of card-owned buffers (decided again) {}, of other buffers (given back) {}. What read card-owned \
         buffers the rule owned, since the start (the reader, the buffers, their creation site, whether the card had written \
         them): {}",
        if protects() { "1" } else { "bare: UNSAFE, no read protection" },
        alive.join(", "),
        made.join(", "),
        mb(left_bytes),
        left_decls,
        mb(owned as f64),
        if protects() { "each page read-guarded" } else { "NOT guarded" },
        cost.0 as f64 / frames,
        cost.1 as f64 / frames / 1e6,
        cost.2 as f64 / frames,
        stalls[0] + stalls[1],
        stalls[0],
        stalls[1],
        stalls[2] as f64 / 1000.0,
        most as f64 / 1000.0,
        UNCHANGED.swap(0, Relaxed),
        declassed[0],
        mb(declassed[1] as f64),
        DECLASSED_ALL.load(Relaxed),
        read_sites().len(),
        learned.len(),
        if learned_text.is_empty() { String::new() } else { format!(" ({})", learned_text.join(", ")) },
        MADE[Why::ReadSite as usize][0].load(Relaxed),
        class_made[0],
        class_made[1],
        if sites.is_empty() { "none".to_string() } else { sites.join(" | ") },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(bind: u16, mem_flags: u16) -> Made {
        Made { bind, mem_flags, allocates: true, ring: false, write_combined: true, site: 0 }
    }

    #[test]
    fn the_switch_reads_its_five_values() {
        assert_eq!(parse_mode(None), Some(Mode::Off));
        assert_eq!(parse_mode(Some("0")), Some(Mode::Off));
        assert_eq!(parse_mode(Some(" census ")), Some(Mode::Census));
        assert_eq!(parse_mode(Some("AUDIT")), Some(Mode::Audit));
        assert_eq!(parse_mode(Some("1")), Some(Mode::On));
        assert_eq!(parse_mode(Some(" Bare")), Some(Mode::Bare));
        assert_eq!(parse_mode(Some("yes")), None);
    }

    /// larp's rule: unordered access or a copy destination, allocated in the
    /// write-combined heap, no readback mark, not a ring member.
    #[test]
    fn the_rule_classes_as_the_title_says() {
        assert_eq!(decide(&made(0x80, 0x01)), Why::CardOwned);
        assert_eq!(decide(&made(0x88, 0x00)), Why::CardOwned);
        assert_eq!(decide(&made(0x104, 0x01)), Why::CardOwned);
        assert_eq!(decide(&made(0x108, 0x01)), Why::CardOwned);
        // The readback mark ((mem_flags >> 3) & 2).
        assert_eq!(decide(&made(0x80, 0x10)), Why::Readback);
        assert_eq!(decide(&made(0x108, 0x11)), Why::Readback);
        // No GPU-write bind.
        assert_eq!(decide(&made(0x08, 0x01)), Why::CpuWritten);
        assert_eq!(decide(&made(0x100, 0x01)), Why::CpuWritten);
        assert_eq!(decide(&made(0x04, 0x10)), Why::CpuWritten);
        // Left out of the card-owned class.
        assert_eq!(decide(&Made { ring: true, ..made(0x88, 0x01) }), Why::Ring);
        assert_eq!(decide(&made(0x80, 0x02)), Why::CpuKind);
        assert_eq!(decide(&Made { write_combined: false, ..made(0x80, 0x01) }), Why::NotWriteCombined);
        assert_eq!(decide(&Made { allocates: false, ..made(0x80, 0x01) }), Why::Borrowed);
        assert_eq!(decide(&made(0x80, 0x980)), Why::Texture);
        assert_eq!(Why::Ring.class(), OTHER);
        assert_eq!(Why::CardOwned.class(), CARD);
    }

    /// Records, their split, a creation over one, a release; then the cut of
    /// a declared write. (One test: the records are the process's.)
    #[test]
    fn records_split_and_cut() {
        let base = 0x7a_0000_0000u64;
        assert_eq!(created(base, 0x1000, made(0x80, 1)), Why::CardOwned);
        assert_eq!(created(base + 0x2000, 0x1000, made(0x08, 1)), Why::CpuWritten);
        assert_eq!(created(base + 0x4000, 0x1000, made(0x80, 0x10)), Why::Readback);
        assert_eq!(split(base, 0x5000), [0x1000, 0x1000, 0x1000, 0, 0x2000]);
        // A buffer made on memory it was given (a view inside another): no
        // record, the one around it stays.
        assert_eq!(created(base + 0x100, 0x100, Made { allocates: false, ..made(0x08, 1) }), Why::Borrowed);
        assert_eq!(split(base, 0x1000), [0x1000, 0, 0, 0, 0]);
        assert_eq!(split(base + 0x800, 0x2000), [0x800, 0, 0x800, 0, 0x1000]);
        assert_eq!(class_at(base + 0xfff), CARD);
        assert_eq!(class_at(base + 0x1000), NONE);
        assert_eq!(class_at(base + 0x2010), CPU);
        // A creation over the readback buffer's memory ends its record.
        created(base + 0x3800, 0x1000, made(0x80, 1));
        assert_eq!(split(base + 0x3000, 0x2000), [0x1000, 0, 0, 0, 0x1000]);
        released(base + 0x3800);
        assert_eq!(split(base + 0x3000, 0x2000), [0, 0, 0, 0, 0x2000]);
        // Shared out by the classes' bytes, all of it.
        moved_part(LANDED, base as usize, 0x3000, 0);
        // The cut of `crate::cardowns`, fed from the records: the card-owned
        // part is left out.
        let owned = [(base, base + 0x1000)];
        assert_eq!(crate::cardowns::cut(owned.iter().copied(), base + 0x800, 0x1000), Some((vec![(base + 0x1000, 0x800)], 0x800)));
        // What the rule may own with `1`: the card-owned buffers' whole
        // pages; the buffer at an address.
        created(base + 0x10_0800, 0x2000, made(0x80, 1));
        created(base + 0x10_2800, 0x3800, made(0x80, 1));
        created(base + 0x10_6000, 0x1000, made(0x08, 1));
        assert_eq!(
            card_owned_pages(base + 0x10_0000, base + 0x20_0000),
            vec![(base + 0x10_1000, base + 0x10_2000), (base + 0x10_3000, base + 0x10_6000)]
        );
        assert_eq!(card_owned_pages(base + 0x10_3100, base + 0x10_5f00), vec![(base + 0x10_4000, base + 0x10_5000)]);
        assert_eq!(buffer_at(base + 0x10_2fff), Some((base + 0x10_2800, base + 0x10_6000)));
        assert_eq!(buffer_at(base + 0x10_7000), None);
        for at in [base + 0x10_0800, base + 0x10_2800, base + 0x10_6000] {
            released(at);
        }
        released(base);
        released(base + 0x2000);
        assert_eq!(split(base, 0x5000), [0, 0, 0, 0, 0x5000]);
        assert_eq!(split(base + 0x10_0000, 0x8000), [0, 0, 0, 0, 0x8000]);
    }

    /// The sites named by the switch, and those learned with their flags and
    /// size.
    #[test]
    fn read_sites_are_named_and_learned() {
        assert_eq!(parse_sites("8105f5, 0x6dc20,title+0x24959d0,,x"), vec![0x81_05f5, 0x6_dc20, 0x249_59d0]);
        assert!(parse_sites("").is_empty());
        let learned = [(0x1234usize, 0x80u16, 1u16, 0x1000u64)];
        assert!(site_reads(0x81_05f5, 0x80, 1, 0x40, &[0x81_05f5], &[]));
        assert!(site_reads(0x1234, 0x80, 1, 0x1000, &[], &learned));
        // Learned with other flags or another size: not that site's.
        assert!(!site_reads(0x1234, 0x80, 1, 0x2000, &[], &learned));
        assert!(!site_reads(0x1234, 0x88, 1, 0x1000, &[], &learned));
        assert_eq!(Why::ReadSite.class(), READBACK);
    }

    /// A read whose fetch changed nothing keeps the class; one whose fetch
    /// changed title memory makes the buffer readback, and only that one.
    #[test]
    fn only_a_read_of_the_cards_bytes_declasses() {
        let base = 0x7b_0000_0000u64;
        created(base, 0x2000, made(0x80, 1));
        created(base + 0x2000, 0x2000, made(0x80, 1));
        read_given(base, base + 0x2000, 1, 0, Some(0));
        assert_eq!(class_at(base + 0x10), CARD);
        read_given(base + 0x2000, base + 0x4000, 1, 0, Some(0x40));
        assert_eq!(class_at(base + 0x10), CARD);
        assert_eq!(class_at(base + 0x2010), READBACK);
        assert!(card_wrote(base + 0x2010) && !card_wrote(base + 0x10));
        released(base);
        released(base + 0x2000);
        assert_eq!(split(base, 0x4000), [0, 0, 0, 0, 0x4000]);
    }

    #[test]
    fn changed_bytes_count_dwords() {
        assert_eq!(changed_bytes(&[0; 16], &[0; 16]), 0);
        let mut b = [0u8; 16];
        b[5] = 1;
        b[15] = 1;
        assert_eq!(changed_bytes(&[0; 16], &b), 8);
        assert_eq!(changed_bytes(&[0; 6], &[1; 6]), 6);
    }
}
