//! Title memory by address, for translated shaders that read and write
//! through raw 40-bit addresses (`victory_shader::emit::SLOT_MEMORY`: the
//! console's ray-tracing structure builder and the programs that walk its
//! structures; the structures themselves lie in plain title memory, in no
//! buffer object).
//!
//! A 64 KiB page in a title buffer that holds all of it is in that buffer's
//! copy ([`crate::shadow`]), which every other access uses. A page outside
//! buffers has a page of its own in an **arena**: memory of ours with a copy
//! on the card ([`crate::shadow::by_address`]). The streamed structures lie
//! anywhere between other data (6.6 GB of title memory in 4 MiB windows, run
//! light-1; 8 GB in windows of 256 KiB, light-2), so a page is what is kept.
//!
//! This module keeps what a shader needs to find the pages:
//!
//! - the **directory**: per 64 KiB page of title address space the number
//!   of the copy that holds the page (0: none) and the page's byte offset
//!   in it; one for all lists, entries only ever go from empty to filled.
//!   The CPU writes it in memory of its own and shaders read a copy of that
//!   on the card, brought up to date as title memory is (over the bus, every
//!   step of every ray waited for it);
//! - per view heap a run of slots with a raw unordered access view of each
//!   numbered copy (slot 0 of the run: a null view, for pages without a
//!   copy);
//! - the **faults**: the page numbers shaders found empty, read back here
//!   once a frame, so the pages are there from the next frame on. A pointer a
//!   shader takes out of memory cannot be known before it runs.
//!
//! **A page that is not there when a shader touches it is a lost access**:
//! the read gives 0, the store is dropped, and the fault note only helps
//! the next frame. For the structure builder that is the same as a dropped
//! stage, so before one of its dispatches the host makes ready what it can
//! see the dispatch name:
//!
//! - 256 KiB from each root view outside buffers, and where title memory has a
//!   packed ("dehydrated") structure there, all of it: the title ships its
//!   structures packed, and the builder's rehydration stages unpack each in
//!   place once it is streamed in;
//! - 4 MiB from each unordered access view outside buffers (structures built);
//! - the page of each pair of root constants that is a title address and of
//!   each root constant that is one in 256-byte units;
//! - the first page of every structure a list's upload memory names
//!   (a top-level build's instances).
//!
//! **What comes back to title memory**: what the builder stores in title
//! buffers of at most [`BACK`] bytes it names (the sizes the title reads to
//! make a structure smaller). Structures and scratch memory stay on the card
//! (the first whole run of the builder wrote garbage over the title's
//! objects). So an arena's page is the only place a structure is whole, and
//! title memory must not go over it: of a page the title wrote only the
//! dwords that changed since they were last taken go up. A packed structure
//! goes up whole when the builder comes to it, whatever is known of it: the
//! same bytes streamed in again do not differ from those last taken, and the
//! card holds them unpacked (run light-3: a quarter of the structures
//! unpacked a second time, into garbage all over their neighbours).
//!
//! **Stores are bounded**: a structure the builder misreads makes it store
//! anywhere. Pages of title buffers take its stores only once one of its
//! dispatches was given that buffer as an unordered access view (its scratch
//! memory, its results); what else a store reaches is an arena's.
//!
//! A packed structure is gone when title memory has no header of it any more
//! (looked at over [`SWEEP`] frames); the pages it alone has are given back.
//!
//! shortcut: a page held for anything else is kept for the rest of the run.
//! shortcut: pages a list does not name are looked at again in turn, over
//! [`SWEEP`] frames.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY};
use windows::Win32::Graphics::Direct3D12::*;

use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::shadow::Shadow;

/// Copies that can be numbered (the run of heap slots is one longer).
const COPIES: u32 = (1 << 12) - 1;
/// A directory page.
const PAGE: u64 = 1 << 16;
/// An arena's bytes.
const ARENA: u64 = 64 << 20;
/// Chunks of [`ARENA`] backed into a single reserved buffer (`32 * 64 MiB = 2 GiB`).
/// Keeping all arenas in one descriptor heap slot eliminates AMD's multi-iteration
/// non-uniform descriptor waterfall loop on every ray-tracing node load.
const ARENA_POOL_CHUNKS: usize = 32;
const ARENA_POOL_BYTES: u64 = ARENA * ARENA_POOL_CHUNKS as u64;

/// Whether BVH arenas are mapped as 64 MiB tiles into a shared 2 GiB reserved
/// raw-UAV buffer (`VICTORY_BVH_ONE_ARENA`, on; `0`: one buffer per arena).
fn one_arena() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_ONE_ARENA").is_none_or(|v| v != "0"))
}
/// What is compared at a time.
const PIECE: usize = 4096;
/// Pages held, at most (3 GiB).
const MOST: usize = 3 << 14;
/// Pages of title memory with small title buffers in them, at most.
const WINDOWS: usize = 512;
/// The biggest packed structure taken for one.
const PACKED: u64 = 64 << 20;
/// For so many frames what a page holds may still be on its way.
const YOUNG: u64 = 4;
/// Free pages there are, at least, when a list is recorded.
const SPARE: usize = 1024;
/// A packed structure not named for so many frames is another one.
const AGAIN: u64 = 8;
/// From a root view; from one that is written (a structure being built).
const VIEW: u64 = 256 << 10;
const BUILT: u64 = 4 << 20;
/// The biggest title buffer whose builder results come back.
const BACK: u64 = 256 << 10;
/// Pages taken from the faults, of one frame and in all, at most, unless
/// [`fault_caps`] says otherwise: a ray in a structure that is not right goes
/// anywhere, and 2,048 a frame took all the pages there are in the first
/// seconds (run light-4).
const FAULTS: usize = 128;
const FAULTS_ALL: usize = 2048;

/// How many pages the faults may bring in, and whether the faults are only
/// watched once that is reached.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FaultCaps {
    /// Of one frame, at least 1 (`VICTORY_MEMORY_FAULTS_FRAME`, [`FAULTS`]).
    frame: usize,
    /// In all (`VICTORY_MEMORY_FAULTS_ALL`, [`FAULTS_ALL`]; `0`: no cap).
    all: Option<usize>,
    /// `VICTORY_MEMORY_FAULTS_WATCH=1`: past the cap in all the fault list is
    /// still read every frame (no sink on the card) and what it names is
    /// counted, nothing is brought in.
    watch: bool,
}

impl FaultCaps {
    const DEFAULT: FaultCaps = FaultCaps {
        frame: FAULTS,
        all: Some(FAULTS_ALL),
        watch: false,
    };

    /// From the settings' text (decimal); what does not read as a number
    /// keeps the default.
    fn parse(all: Option<&str>, frame: Option<&str>, watch: Option<&str>) -> FaultCaps {
        let number = |text: Option<&str>| text.and_then(|t| t.trim().parse::<usize>().ok());
        FaultCaps {
            frame: number(frame).map_or(FAULTS, |n| n.max(1)),
            all: match number(all) {
                Some(0) => None,
                Some(n) => Some(n),
                None => Some(FAULTS_ALL),
            },
            watch: watch.is_some_and(|w| w.trim() == "1"),
        }
    }

    /// Whether `faulted` pages taken from faults reach the cap in all.
    fn reached(&self, faulted: usize) -> bool {
        self.all.is_some_and(|all| faulted >= all)
    }

    /// Whether faults may take the last [`SPARE`] pages of [`MOST`] (only
    /// up to the default cap in all: more could leave the builder none).
    fn may_take_spare(&self) -> bool {
        self.all.is_some_and(|all| all <= FAULTS_ALL)
    }
}

/// The cap in all as the status line says it.
struct CapText(Option<usize>);

impl std::fmt::Display for CapText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(n) => write!(f, "{n}"),
            None => f.write_str("no cap"),
        }
    }
}

/// [`FaultCaps`] of this run, read once; an INFO line names them when they
/// are not the defaults.
fn fault_caps() -> FaultCaps {
    static CAPS: std::sync::OnceLock<FaultCaps> = std::sync::OnceLock::new();
    *CAPS.get_or_init(|| {
        let var = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        let (all, frame, watch) =
            (var("VICTORY_MEMORY_FAULTS_ALL"), var("VICTORY_MEMORY_FAULTS_FRAME"), var("VICTORY_MEMORY_FAULTS_WATCH"));
        let caps = FaultCaps::parse(all.as_deref(), frame.as_deref(), watch.as_deref());
        if caps != FaultCaps::DEFAULT {
            tracing::info!(
                all = %CapText(caps.all),
                frame = caps.frame,
                watch = caps.watch,
                "title memory by address: pages taken from faults, at most (VICTORY_MEMORY_FAULTS_ALL, VICTORY_MEMORY_FAULTS_FRAME, VICTORY_MEMORY_FAULTS_WATCH)"
            );
        }
        caps
    })
}
/// Frames over which every page is looked at once.
const SWEEP: usize = 128;
/// For so many frames after it changed a copy is brought up by every list
/// ([`Memory::bring_up`]).
const DIRTY_WINDOW: u64 = YOUNG + 4;

/// What a draw or dispatch does with title memory by address.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Use {
    Reads,
    /// Stores by address, as the structure builder; `back`: its results in
    /// small title buffers come back.
    Builds { back: bool },
}

/// A page of title memory in an arena.
struct Held {
    /// Where in the arena's CPU memory, its descriptor slot in `views`, its
    /// byte offset inside `views[slot]`, its index in `arena_chunks` (when
    /// pooled), and the arena chunk's `Shadow`.
    at: usize,
    slot: usize,
    gpu_offset: u64,
    chunk: Option<usize>,
    shadow: Arc<Shadow>,
    /// The write-watch asking after which it was last taken (0: never).
    taken: u64,
    /// The frame it was last looked at in, and the one it came in.
    looked: u64,
    born: u64,
    /// Packed structures that have bytes in it, and whether it is held for
    /// them alone.
    owners: u32,
    theirs: bool,
}

/// A shared 2 GiB reserved raw-UAV buffer whose 64 MiB chunks are backed
/// incrementally by default heaps, all sharing one descriptor slot (`slot`).
struct ArenaPool {
    buffer: ID3D12Resource,
    slot: usize,
    next_chunk: usize,
    _heaps: Vec<ID3D12Heap>,
}

/// One 64 MiB chunk inside an [`ArenaPool`], with dirty-frame and free-page
/// tracking so [`Memory::bring_up`] skips `GetWriteWatch` on untouched static
/// BVH chunks.
struct ArenaChunk {
    shadow: Arc<Shadow>,
    dirty_frame: u64,
    free_pages: u32,
}

/// A free arena page ready to assign in [`Memory::map`] / [`Memory::place`].
struct FreePage {
    slot: usize,
    gpu_offset: u64,
    chunk: Option<usize>,
    at: usize,
    shadow: Arc<Shadow>,
}

/// A packed structure the builder came to.
struct Packed {
    /// The frame it last did.
    frame: u64,
    len: u64,
    /// Its first two dwords in title memory.
    header: u64,
}

struct Memory {
    /// The CPU's entries (number, offset), and the copy shaders read.
    directory: (*mut u32, Arc<Shadow>),
    faults: (ID3D12Resource, *mut u32, u64),
    /// GPU-local sink swapped in for `Ready::faults` once the cap in all is
    /// reached ([`FaultCaps`]; not with `watch`) so unmapped-page fault stores
    /// stay in GPU L2 instead of crossing PCIe.
    fault_sink: Option<(ID3D12Resource, u64)>,
    /// Descriptor slot `n` (heap slot `base + 1 + n`): `(resource, byte_len)`.
    views: Vec<(ID3D12Resource, u64)>,
    /// Per descriptor slot: `Some(shadow)` for title buffers, windows, and
    /// standalone arenas; `None` for shared [`ArenaPool`] slots whose chunks
    /// live in `arena_chunks`.
    slot_shadows: Vec<Option<Arc<Shadow>>>,
    /// Shared reserved BVH arena pools (up to 2 GiB each).
    arena_pools: Vec<ArenaPool>,
    /// Chunk shadows backed inside `arena_pools` (refreshed in [`bring_up`]).
    arena_chunks: Vec<ArenaChunk>,
    /// Last frame in which `directory` was modified (`fill`/`close`/`gone`).
    directory_dirty_frame: u64,
    /// Monotonic counter bumped whenever `directory` or an `ArenaChunk`
    /// transitions to dirty in the current frame.
    dirty_epoch: u64,
    /// Places of title buffers' copies among `views`.
    numbers: HashMap<usize, usize>,
    /// Arenas: chunk shadow, CPU address.
    arenas: Vec<(Arc<Shadow>, usize)>,
    /// By title page.
    pages: HashMap<u64, Held>,
    /// Their numbers in the order they came, and where the sweep is.
    order: Vec<u64>,
    sweep: usize,
    /// Windows of title memory itself ([`Memory::map`]).
    windows: usize,
    /// Packed structures the builder came to: the frame it last did.
    packed: HashMap<u64, Packed>,
    /// Their addresses in the order they came, and where the sweep is.
    packed_order: Vec<u64>,
    packed_sweep: usize,
    /// Places of pages that are free.
    free: Vec<FreePage>,
    /// Copies of title buffers the builder may store in.
    open: std::collections::HashSet<usize>,
    /// Pages taken from faults.
    faulted: usize,
    /// Per host view heap (by address): the first slot of its run, and how
    /// many views have their descriptor there.
    heaps: HashMap<usize, (u32, u32)>,
    /// The frame the faults were last read in.
    frame: u64,
    /// Pages asked for this frame that are not the title's memory.
    refused: std::collections::HashSet<u64>,
    /// Reusable 64 KiB scratch buffer for [`bring`] so each dirty page takes
    /// one `copy_mapped` call instead of 16 separate 4 KiB calls.
    bring_buf: Box<[u8; PAGE as usize]>,
    stats: Stats,
    /// What was last published for [`ReadyMemo`], and its generation
    /// ([`Memory::publish`]).
    published: Option<Published>,
    generation: u64,
    /// The programs that used memory by address since the faults were last
    /// read (diagnostics builds only).
    #[cfg(feature = "diagnostics")]
    programs: std::collections::BTreeSet<String>,
    #[cfg(feature = "diagnostics")]
    dump: dump::Dump,
    #[cfg(feature = "diagnostics")]
    trace: trace::Trace,
}

/// Since the last report.
#[derive(Default)]
struct Stats {
    from: Option<(std::time::Instant, u64)>,
    uses: [u64; 2],
    faults: u64,
    unknown: u64,
    back: u64,
    /// Pages looked at, bytes that changed, packed structures sent.
    looked: u64,
    changed: u64,
    packed: u64,
    packed_bytes: u64,
    gone: u64,
    /// Pages that came for an address in constants, a written view, another
    /// view, a structure named in upload memory.
    came: [u64; 4],
    /// Scans of upload memory for structures named there
    /// ([`Memory::named_in_upload`]), and their bytes.
    upload_scans: u64,
    upload_scanned: u64,
    micros: u64,
    /// With [`FaultCaps::watch`], past the cap: frames, pages the faults
    /// named that had no copy, of them the title's, and some of those.
    watched_frames: u64,
    watched: [u64; 2],
    watched_some: std::collections::BTreeSet<u64>,
    /// Generations published ([`Memory::publish`]).
    generations: u64,
}

// SAFETY: the mappings are of memory the struct owns; all access is under
// the mutex.
unsafe impl Send for Memory {}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// Whether a dispatch whose by-address arguments its list made ready before
/// is found done without the lock (`VICTORY_MEMORY_READY_MEMO`, on; `0`:
/// every dispatch goes through [`ready`] under the lock, as before). With it
/// also: a page that has a copy is not asked of the write watch again
/// ([`Memory::possible_held`]), and the copies are declared once per list
/// for its landings while they stay the same ([`Memory::bring_up_land`]).
/// Off by itself while `VICTORY_BVH_TRACE=1` or `VICTORY_MEMORY_DUMP` is set
/// (diagnostics): they note every dispatch under the lock.
pub(crate) fn ready_memo_on() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        static NOTING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let noting = *NOTING.get_or_init(|| {
            std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1") || std::env::var_os("VICTORY_MEMORY_DUMP").is_some()
        });
        if noting {
            return false;
        }
    }
    crate::toggled!("VICTORY_MEMORY_READY_MEMO")
}

/// What [`Memory::publish`] last put out, for [`ReadyMemo`] to look at
/// without the lock: the generation, the frame whose upkeep is done, and
/// whether a builder dispatch would find its spare pages ([`SPARE`]).
static GENERATION: AtomicU64 = AtomicU64::new(0);
static FRAME_SEEN: AtomicU64 = AtomicU64::new(u64::MAX);
static SPARE_THERE: AtomicBool = AtomicBool::new(false);

/// Since the last memory line: dispatches that read and that build found
/// done without the lock ([`ReadyMemo`]); times the lock was waited for and
/// microseconds, by lists (in [`ready`]) and by submissions (landings).
static FOUND: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static WAITS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Who takes the lock, for [`WAITS`].
#[derive(Clone, Copy)]
enum Waiter {
    List = 0,
    Submission = 2,
}

/// [`MEMORY`] locked; a wait for it is counted and timed ([`WAITS`]).
fn lock_memory(by: Waiter) -> std::sync::MutexGuard<'static, Option<Memory>> {
    match MEMORY.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let since = std::time::Instant::now();
            let guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
            WAITS[by as usize].fetch_add(1, Ordering::Relaxed);
            WAITS[by as usize + 1].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
            guard
        }
    }
}

/// What [`ready`] reads of the shared state that a list's second call with
/// the same arguments would find otherwise than its first did. A change of
/// any is another generation ([`Memory::publish`]):
///
/// - `frame`: the frame's upkeep (faults taken, pages looked at again);
/// - `views`, `chunks`, `arenas`: a copy numbered, an arena or pool made
///   (the heap's run of views grows, the copies declared change);
/// - `dirty_epoch`: the directory or an arena chunk first changed in a
///   frame. Pages brought in or given back, by any list or landing, change
///   the directory and the arenas, and reach a list through the copies it
///   declared (their refreshes run at its submission and take what is
///   there then); what the list declares changes only with this epoch and
///   the counts above (the key of [`Memory::bring_up`] in [`ready`]);
/// - `sink`: the faults written to the card's sink ([`Ready::faults`]);
/// - `heaps`: a view heap given its run;
/// - `open`, `windows`: a title buffer the builder may store in, a window of
///   title memory made (they come with a directory change anyway).
///
/// Not in it: the directory's own address (made once, never moved).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Published {
    frame: u64,
    views: usize,
    chunks: usize,
    arenas: usize,
    dirty_epoch: u64,
    sink: bool,
    heaps: usize,
    open: usize,
    windows: usize,
}

/// Whether `now` differs from what was published last (and is then kept).
fn another_generation(last: &mut Option<Published>, now: Published) -> bool {
    if *last == Some(now) {
        return false;
    }
    *last = Some(now);
    true
}

/// Whether a call memoised at `generation` may be found done: nothing
/// [`Published`] changed since (`published`), the frame's upkeep is done
/// (`seen`, against `frame`; the first call of a frame never is), and a
/// dispatch that builds finds its spare pages (else [`ready`] would make an
/// arena first).
fn may_skip(generation: u64, published: u64, seen: u64, frame: u64, spare: bool, builds: bool) -> bool {
    generation == published && seen == frame && (spare || !builds)
}

/// Per list ([`crate::draw::State`]): the by-address arguments [`ready`] made
/// ready in it in one generation, so a dispatch with the same ones skips the
/// lock. A list's second call with the same arguments finds every page,
/// copy and declaration its first asked for already in the list
/// ([`HostList::first_use`], kept until the list's reset), so it would map,
/// bring and declare nothing and give the same [`Ready`]: as long as the host
/// list, the view heap and the generation are the same.
#[derive(Default)]
pub(crate) struct ReadyMemo {
    /// The host list and view heap (by address), the generation, and what
    /// `ready` gave them.
    list: usize,
    heap: usize,
    generation: u64,
    ready: Option<Ready>,
    /// The arguments made ready, by their hash, whole ([`ReadyMemo::key_of`]).
    named: HashMap<u64, Box<[u64]>, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The arguments of the call under way.
    key: Vec<u64>,
    /// What the list's landings declared last ([`Memory::bring_up_land`]).
    land: Option<LandSig>,
    /// The scratch the caller gathers the arguments in (kept for its room).
    pub(crate) scratch: (Vec<u64>, Vec<u64>, Vec<u32>),
}

impl ReadyMemo {
    /// Forgets all: a new host list has declared nothing.
    pub(crate) fn forget(&mut self) {
        self.ready = None;
        self.named.clear();
        self.land = None;
    }

    /// Whether nothing is known.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.ready.is_none() && self.named.is_empty() && self.land.is_none()
    }

    /// Tests: a call and a landing noted, as `ready` notes them.
    #[cfg(test)]
    pub(crate) fn note_for_test(&mut self) {
        self.key_of(&[0x10_0000_0000], &[], &[1, 2], Use::Reads, None);
        self.keep(1, 2, 3, Ready { directory: 4, faults: 5, base: 6 });
        self.land = Some(LandSig { list: 1, title_writes: 0, slots: 0, chunks: Vec::new() });
    }

    /// The call's arguments into `key`: what it does, its threads, and each
    /// list with its length.
    fn key_of(&mut self, addresses: &[u64], written: &[u64], constants: &[u32], use_: Use, threads: Option<[u32; 3]>) {
        let key = &mut self.key;
        key.clear();
        key.push(match use_ {
            Use::Reads => 0,
            Use::Builds { back: false } => 1,
            Use::Builds { back: true } => 2,
        });
        match threads {
            Some([x, y, z]) => key.extend([u64::from(x) | u64::from(y) << 32, u64::from(z)]),
            None => key.extend([u64::MAX, u64::MAX]),
        }
        key.push(addresses.len() as u64);
        key.extend_from_slice(addresses);
        key.push(written.len() as u64);
        key.extend_from_slice(written);
        key.push(constants.len() as u64);
        key.extend(constants.iter().map(|&c| u64::from(c)));
    }

    fn hash(key: &[u64]) -> u64 {
        use std::hash::Hasher as _;
        let mut h = crate::host::AddressHash::default();
        for &word in key {
            h.write_u64(word);
        }
        h.finish()
    }

    /// What `ready` gave the call in `key` before, if it may be found done
    /// (`may`: [`may_skip`] for the memo's generation).
    fn found(&self, list: usize, heap: usize, may: impl FnOnce(u64) -> bool) -> Option<Ready> {
        let ready = self.ready?;
        if self.list != list || self.heap != heap || self.named.is_empty() {
            return None;
        }
        let known = self.named.get(&Self::hash(&self.key))?;
        (known[..] == self.key[..] && may(self.generation)).then_some(ready)
    }

    /// The call in `key` was made ready at `generation` and gave `ready`.
    fn keep(&mut self, list: usize, heap: usize, generation: u64, ready: Ready) {
        if self.list != list || self.heap != heap || self.generation != generation || self.ready != Some(ready) {
            self.named.clear();
            (self.list, self.heap, self.generation, self.ready) = (list, heap, generation, Some(ready));
        }
        // (A hash met by other arguments: those are found no more.)
        self.named.insert(Self::hash(&self.key), self.key.as_slice().into());
    }
}

/// What [`Memory::bring_up`] with landings declares in a list: the list, how
/// often title memory was written in it before ([`HostList::title_writes`]:
/// what was declared before such a write is declared again after it), the
/// numbered copies, and the arena chunks it brings up (a bit each).
#[derive(Clone, Debug, PartialEq)]
struct LandSig {
    list: usize,
    title_writes: u64,
    slots: usize,
    chunks: Vec<u64>,
}

/// For the log (`VICTORY_COPY_WAIT_TRACE`): what `shadow` is to title memory
/// by address, if anything. Does not wait for the lock.
pub(crate) fn role_of(shadow: &Shadow) -> Option<&'static str> {
    let memory = match MEMORY.try_lock() {
        Ok(m) => m,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return Some("not known (busy)"),
    };
    let memory = memory.as_ref()?;
    let this = std::ptr::from_ref(shadow);
    if std::ptr::eq(Arc::as_ptr(&memory.directory.1), this) {
        return Some("the directory");
    }
    if memory.slot_shadows.iter().flatten().any(|s| std::ptr::eq(Arc::as_ptr(s), this)) {
        return Some(if shadow.is_window() { "a window of a page with small buffers" } else { "a numbered title buffer" });
    }
    memory.arena_chunks.iter().any(|c| std::ptr::eq(Arc::as_ptr(&c.shadow), this)).then_some("an arena chunk")
}

/// What a draw binds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Ready {
    pub(crate) directory: u64,
    pub(crate) faults: u64,
    /// The view heap slot of the null view; copy `n`'s view is `n` further.
    pub(crate) base: u32,
}

impl Memory {
    fn new() -> Option<Memory> {
        let host = host()?;
        let bytes = u64::from(MEMORY_PAGES) * 8;
        // Zeroed, and watched for writes as the title's memory is.
        let entries = crate::upload::reserve(bytes as usize)?;
        let directory = crate::shadow::by_address(entries as u64, bytes)?;
        crate::host::name(&directory.buffer, || "title memory by address: directory".into());
        let (faults, data) = host.shared_buffer(u64::from(MEMORY_FAULTS) * 4)?;
        crate::host::name(&faults, || "title memory by address: faults".into());
        // SAFETY: a fresh mapping of at least that many bytes.
        unsafe { std::ptr::write_bytes(data, 0, MEMORY_FAULTS as usize * 4) };
        // SAFETY: a live buffer.
        let gpu = unsafe { faults.GetGPUVirtualAddress() };
        tracing::info!("title memory by address: a shader reads or writes through raw addresses");
        let mut views = Vec::new();
        let mut slot_shadows = Vec::new();
        let mut arena_pools = Vec::new();
        // Reserve descriptor slot 0 (`copy == 1`, heap slot `base + 1`) up front
        // for `ArenaPool 0` so shaders' wave-uniform `copy == 1` fast path always
        // hits the 2 GiB BVH arena pool (0 bytes of VRAM until chunks are mapped).
        if one_arena()
            && let Some(buffer) = host.reserved_uav_buffer(ARENA_POOL_BYTES)
        {
            crate::host::name(&buffer, || "title memory by address: arena pool 0".into());
            views.push((buffer.clone(), ARENA_POOL_BYTES));
            slot_shadows.push(None);
            arena_pools.push(ArenaPool {
                buffer,
                slot: 0,
                next_chunk: 0,
                _heaps: Vec::new(),
            });
            tracing::info!(
                pool = 0,
                slot = 0,
                size_mb = ARENA_POOL_BYTES >> 20,
                "title memory by address: unified reserved arena pool ready (VICTORY_BVH_ONE_ARENA)"
            );
        }
        Some(Memory {
            directory: (entries as *mut u32, directory),
            faults: (faults, data.cast::<u32>(), gpu),
            fault_sink: None,
            views,
            slot_shadows,
            arena_pools,
            arena_chunks: Vec::new(),
            directory_dirty_frame: 0,
            dirty_epoch: 0,
            numbers: HashMap::new(),
            arenas: Vec::new(),
            pages: HashMap::new(),
            order: Vec::new(),
            sweep: 0,
            windows: 0,
            packed: HashMap::new(),
            packed_order: Vec::new(),
            packed_sweep: 0,
            free: Vec::new(),
            open: Default::default(),
            faulted: 0,
            heaps: HashMap::new(),
            frame: u64::MAX,
            refused: Default::default(),
            bring_buf: Box::new([0u8; PAGE as usize]),
            stats: Stats::default(),
            published: None,
            generation: GENERATION.load(Ordering::Relaxed),
            #[cfg(feature = "diagnostics")]
            programs: Default::default(),
            #[cfg(feature = "diagnostics")]
            dump: Default::default(),
            #[cfg(feature = "diagnostics")]
            trace: Default::default(),
        })
    }

    /// GPU virtual address for shader fault writes: switches to a GPU-local
    /// sink once the cap in all is reached so fault stores stop crossing
    /// PCIe (not while the faults are watched, [`FaultCaps::watch`]).
    fn faults_gpu(&mut self) -> u64 {
        let caps = fault_caps();
        if caps.reached(self.faulted) && !caps.watch {
            if self.fault_sink.is_none()
                && let Some(host) = host()
                && let Some(buf) = host.uav_buffer(u64::from(MEMORY_FAULTS) * 4)
            {
                crate::host::name(&buf, || "title memory by address: fault sink".into());
                // SAFETY: a live buffer.
                let gpu = unsafe { buf.GetGPUVirtualAddress() };
                self.fault_sink = Some((buf, gpu));
            }
            if let Some((_, gpu)) = &self.fault_sink {
                return *gpu;
            }
        }
        self.faults.2
    }

    /// The directory's entry of `page`.
    fn entry(&self, page: u64) -> *mut u32 {
        debug_assert!(page < u64::from(MEMORY_PAGES));
        // SAFETY: inside the directory.
        unsafe { self.directory.0.add(page as usize * 2) }
    }

    /// The place in `copies` of the copy that holds `page`, if one does.
    fn copy_of(&self, page: u64) -> Option<usize> {
        if page >= u64::from(MEMORY_PAGES) {
            return None;
        }
        // SAFETY: an entry of the directory.
        ((unsafe { self.entry(page).read() } & !MEMORY_READ_ONLY) as usize).checked_sub(1)
    }

    /// Whether `page` can be given a place: in the directory, not turned down
    /// this frame, and the title's GPU memory. (A shader's pointer, or a
    /// constant taken for an address, may be anything.)
    fn possible(&mut self, page: u64) -> bool {
        if !in_directory(page) || self.refused.contains(&page) {
            return false;
        }
        let ours = title_page(page);
        if !ours {
            self.refused.insert(page);
            self.stats.unknown += 1;
        }
        ours
    }

    /// [`Memory::possible`], but with `quick` a page that has a copy and is
    /// committed is not asked of the write watch again: it was the title's
    /// when it was given its copy (through `possible`, or as a page of a
    /// title buffer's copy). The working-set question stays, as does a page
    /// turned down this frame. (A held page whose memory went: `possible`.)
    fn possible_held(&mut self, page: u64, quick: bool) -> bool {
        if quick
            && in_directory(page)
            && !self.refused.contains(&page)
            && self.copy_of(page).is_some()
            && crate::texture::committed((page * PAGE) as *const u8, PAGE as usize)
        {
            return true;
        }
        self.possible(page)
    }

    /// What [`ReadyMemo`] looks at, put out before the lock is let go
    /// (every place that takes it and may change something calls this):
    /// another generation if [`Published`] changed. The generation of what
    /// was done under the lock just now.
    fn publish(&mut self) -> u64 {
        let now = Published {
            frame: self.frame,
            views: self.views.len(),
            chunks: self.arena_chunks.len(),
            arenas: self.arenas.len(),
            dirty_epoch: self.dirty_epoch,
            sink: self.fault_sink.is_some(),
            heaps: self.heaps.len(),
            open: self.open.len(),
            windows: self.windows,
        };
        if another_generation(&mut self.published, now) {
            self.generation += 1;
            self.stats.generations += 1;
        }
        FRAME_SEEN.store(self.frame, Ordering::Relaxed);
        SPARE_THERE.store(self.free.len() >= SPARE || self.pages.len() + self.free.len() >= MOST, Ordering::Relaxed);
        GENERATION.store(self.generation, Ordering::Release);
        self.generation
    }

    /// What [`Memory::bring_up`] with landings would declare in `list` now.
    fn land_sig(&self, list: &HostList) -> LandSig {
        let mut chunks = vec![0u64; self.arena_chunks.len().div_ceil(64)];
        for (i, chunk) in self.arena_chunks.iter().enumerate() {
            if self.brought_up(chunk, true) {
                chunks[i / 64] |= 1 << (i % 64);
            }
        }
        LandSig {
            list: std::ptr::from_ref(list) as usize,
            title_writes: list.title_writes(),
            slots: self.slot_shadows.len(),
            chunks,
        }
    }

    /// [`Memory::bring_up`] for a landing at the submission of `list`. With
    /// `memo` (`VICTORY_MEMORY_READY_MEMO`) only when it would declare other
    /// copies than it did for the list's last landing, or title memory was
    /// written in the list since: else every refresh it asks for is found
    /// declared already (once per range until a write of title memory,
    /// `HostList::defer_refresh`), and the 60-90 of them were asked for
    /// again for every structure, under the lock.
    fn bring_up_land(&self, list: &HostList, memo: Option<&mut Option<LandSig>>) {
        let Some(last) = memo else {
            self.bring_up(list, true);
            return;
        };
        let sig = self.land_sig(list);
        if last.as_ref() == Some(&sig) {
            return;
        }
        self.bring_up(list, true);
        *last = Some(sig);
    }

    /// Gives a copy a descriptor slot number, if one is left.
    fn number(&mut self, shadow: Arc<Shadow>) -> Option<usize> {
        let key = Arc::as_ptr(&shadow) as usize;
        if let Some(&n) = self.numbers.get(&key) {
            return Some(n);
        }
        if self.views.len() >= COPIES as usize {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(COPIES, "title memory by address: no number left for another copy; its pages read zeros"));
            return None;
        }
        // SAFETY: a live buffer.
        let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
        if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
            return None;
        }
        let len = shadow.span().1;
        self.views.push((shadow.buffer.clone(), len));
        self.slot_shadows.push(Some(shadow));
        let n = self.views.len() - 1;
        self.numbers.insert(key, n);
        Some(n)
    }

    /// Gives `page` a place, if it has none and the memory is the title's;
    /// whether it has one then.
    fn map(&mut self, page: u64) -> bool {
        if self.copy_of(page).is_some() {
            return true;
        }
        if !self.possible(page) {
            return false;
        }
        let start = page * PAGE;
        if crate::shadow::in_buffer(start, PAGE).is_some() {
            let Some(shadow) = crate::shadow::find(start, PAGE) else {
                return false;
            };
            let fresh = !self.numbers.contains_key(&(Arc::as_ptr(&shadow) as usize));
            let Some(n) = self.number(shadow.clone()) else {
                return false;
            };
            // Every page the copy holds whole, not only the one asked for.
            // shortcut: a page of a title buffer inside this one that has a
            // copy of its own is given this copy too.
            if fresh {
                let (first, len) = shadow.span();
                let mut at = first.next_multiple_of(PAGE);
                let mut wrote = false;
                while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                    let entry = self.entry(at / PAGE);
                    // SAFETY: an entry of the directory.
                    if unsafe { entry.read() } == 0 {
                        close(entry, n, at - first);
                        wrote = true;
                    }
                    at += PAGE;
                }
                if wrote {
                    self.mark_directory_dirty();
                }
            }
            // SAFETY: as above.
            if unsafe { self.entry(page).read() } == 0 {
                close(self.entry(page), n, start - shadow.span().0);
                self.mark_directory_dirty();
            }
            return true;
        }
        // Small title buffers in it: what the builder stores in them comes
        // back, so title memory itself.
        if self.windows < WINDOWS && crate::shadow::small_buffer_in(start, PAGE, BACK) {
            if let Some(shadow) = crate::shadow::by_address(start, PAGE)
                && let Some(n) = self.number(shadow)
            {
                self.windows += 1;
                fill(self.entry(page), n, 0);
                self.mark_directory_dirty();
                return true;
            }
            return false;
        }
        if self.pages.len() >= MOST {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(MOST, "title memory by address: no more pages are taken; others read zeros"));
            return false;
        }
        if let Some(fp) = self.pop_free() {
            self.hold(page, fp);
            return true;
        }
        if !self.another() {
            return false;
        }
        let Some(fp) = self.pop_free() else {
            return false;
        };
        self.hold(page, fp);
        true
    }

    /// Marks the directory as modified in the current frame so [`bring_up`]
    /// refreshes it while in-flight lists may still need the new entries.
    fn mark_directory_dirty(&mut self) {
        if self.directory_dirty_frame != self.frame {
            self.directory_dirty_frame = self.frame;
            self.dirty_epoch = self.dirty_epoch.wrapping_add(1);
        }
    }

    /// Marks an [`ArenaChunk`] as modified in the current frame so [`bring_up`]
    /// refreshes it while skipping `GetWriteWatch` on untouched static chunks.
    fn mark_chunk_dirty(&mut self, chunk: Option<usize>) {
        if let Some(ci) = chunk
            && let Some(c) = self.arena_chunks.get_mut(ci)
            && c.dirty_frame != self.frame
        {
            c.dirty_frame = self.frame;
            self.dirty_epoch = self.dirty_epoch.wrapping_add(1);
        }
    }

    /// Pops one free arena page and updates its chunk's `free_pages` count.
    fn pop_free(&mut self) -> Option<FreePage> {
        let fp = self.free.pop()?;
        if let Some(ci) = fp.chunk
            && let Some(c) = self.arena_chunks.get_mut(ci)
        {
            c.free_pages = c.free_pages.saturating_sub(1);
        }
        Some(fp)
    }

    /// Allocates a new 64 MiB arena chunk into a shared 2 GiB reserved buffer
    /// pool when available (`VICTORY_BVH_ONE_ARENA=1`), falling back to a
    /// standalone `by_address` buffer if VRAM budget or tiled resources refuse.
    fn another_pooled(&mut self, at: usize) -> Option<(usize, u64, Option<usize>, Arc<Shadow>)> {
        if !one_arena() {
            return None;
        }
        let pool_idx = match self.arena_pools.iter().position(|p| p.next_chunk < ARENA_POOL_CHUNKS) {
            Some(i) => i,
            None => {
                if self.views.len() >= COPIES as usize {
                    return None;
                }
                let buffer = host()?.reserved_uav_buffer(ARENA_POOL_BYTES)?;
                crate::host::name(&buffer, || format!("title memory by address: arena pool {}", self.arena_pools.len()));
                let slot = self.views.len();
                self.views.push((buffer.clone(), ARENA_POOL_BYTES));
                self.slot_shadows.push(None);
                self.arena_pools.push(ArenaPool {
                    buffer,
                    slot,
                    next_chunk: 0,
                    _heaps: Vec::new(),
                });
                tracing::info!(
                    pool = self.arena_pools.len() - 1,
                    slot,
                    size_mb = ARENA_POOL_BYTES >> 20,
                    "title memory by address: unified reserved arena pool ready (VICTORY_BVH_ONE_ARENA)"
                );
                self.arena_pools.len() - 1
            }
        };
        let (reserved, slot, chunk_offset) = {
            let p = &self.arena_pools[pool_idx];
            (p.buffer.clone(), p.slot, p.next_chunk as u64 * ARENA)
        };
        let (shadow, heap) = crate::shadow::by_address_in(at as u64, ARENA, reserved, chunk_offset)?;
        let pool = &mut self.arena_pools[pool_idx];
        pool.next_chunk += 1;
        pool._heaps.push(heap);
        let chunk_idx = self.arena_chunks.len();
        self.arena_chunks.push(ArenaChunk {
            shadow: shadow.clone(),
            dirty_frame: self.frame,
            free_pages: (ARENA / PAGE) as u32,
        });
        self.dirty_epoch = self.dirty_epoch.wrapping_add(1);
        Some((slot, chunk_offset, Some(chunk_idx), shadow))
    }

    /// Another arena's pages.
    fn another(&mut self) -> bool {
        let Some(at) = crate::upload::reserve(ARENA as usize) else {
            return false;
        };
        let (slot, chunk_offset, chunk, shadow) = match self.another_pooled(at) {
            Some(pooled) => pooled,
            None => {
                let Some(shadow) = crate::shadow::by_address(at as u64, ARENA) else {
                    return false;
                };
                let Some(slot) = self.number(shadow.clone()) else {
                    return false;
                };
                (slot, 0, None, shadow)
            }
        };
        self.arenas.push((shadow.clone(), at));
        // The lowest first.
        self.free.extend((0..(ARENA / PAGE) as usize).rev().map(|i| FreePage {
            slot,
            gpu_offset: chunk_offset + i as u64 * PAGE,
            chunk,
            at: at + i * PAGE as usize,
            shadow: shadow.clone(),
        }));
        true
    }

    /// `page` is held at `fp` in an arena.
    fn hold(&mut self, page: u64, fp: FreePage) {
        let (slot, gpu_offset) = (fp.slot, fp.gpu_offset);
        self.pages.insert(
            page,
            Held {
                at: fp.at,
                slot,
                gpu_offset,
                chunk: fp.chunk,
                shadow: fp.shadow,
                taken: 0,
                looked: u64::MAX,
                born: self.frame,
                owners: 0,
                theirs: false,
            },
        );
        self.order.push(page);
        fill(self.entry(page), slot, gpu_offset);
        self.mark_directory_dirty();
    }

    /// The packed structure at `address` is gone: the pages it alone had are
    /// given back.
    fn gone(&mut self, address: u64) {
        let Some(packed) = self.packed.remove(&address) else { return };
        let mut cleared = false;
        for page in address / PAGE..=(address + packed.len - 1) / PAGE {
            let Some(held) = self.pages.get_mut(&page) else { continue };
            held.owners = held.owners.saturating_sub(1);
            if held.owners == 0 && held.theirs {
                let chunk = held.chunk;
                let fp = FreePage {
                    slot: held.slot,
                    gpu_offset: held.gpu_offset,
                    chunk,
                    at: held.at,
                    shadow: held.shadow.clone(),
                };
                if let Some(ci) = chunk
                    && let Some(c) = self.arena_chunks.get_mut(ci)
                {
                    c.free_pages += 1;
                }
                self.free.push(fp);
                self.pages.remove(&page);
                // SAFETY: an entry of the directory, under the mutex.
                unsafe { self.entry(page).write_volatile(0) };
                cleared = true;
            }
        }
        if cleared {
            self.mark_directory_dirty();
        }
        self.stats.gone += 1;
    }

    /// Whether the packed structure at `address` is still in title memory.
    fn there(&self, address: u64) -> bool {
        let mut header = [0u8; 8];
        crate::texture::committed(address as *const u8, 8) && {
            crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
            self.packed.get(&address).is_some_and(|p| p.header == u64::from_le_bytes(header))
        }
    }

    /// Looks at some of the pages and packed structures again.
    fn look_again(&mut self) {
        for _ in 0..self.order.len().div_ceil(SWEEP) {
            self.sweep = (self.sweep + 1) % self.order.len();
            let page = self.order[self.sweep];
            if self.pages.contains_key(&page) {
                self.bring(page, page + 1);
            } else {
                self.order.swap_remove(self.sweep);
                if self.order.is_empty() {
                    break;
                }
            }
        }
        for _ in 0..self.packed_order.len().div_ceil(SWEEP) {
            self.packed_sweep = (self.packed_sweep + 1) % self.packed_order.len();
            let address = self.packed_order[self.packed_sweep];
            if !self.packed.contains_key(&address) {
                self.packed_order.swap_remove(self.packed_sweep);
                if self.packed_order.is_empty() {
                    break;
                }
            } else if !self.there(address) {
                self.gone(address);
            }
        }
    }

    /// A dispatch of the builder was given `address` to write: if it is in a
    /// title buffer's copy, stores by address reach that from here on.
    fn opens(&mut self, address: u64) {
        let Some(n) = self.map(address / PAGE).then(|| self.copy_of(address / PAGE)).flatten() else {
            return;
        };
        if self.pages.contains_key(&(address / PAGE)) || !self.open.insert(n) {
            return;
        }
        let Some(shadow) = self.slot_shadows.get(n).and_then(Option::as_ref) else {
            return;
        };
        // (Its pages hold what the CPU writes beside the builder's scratch.)
        shadow.keep_stores();
        let (first, len) = shadow.span();
        tracing::info!(
            start = format_args!("{first:#x}"),
            len,
            "title memory by address: the structure builder may store in a title buffer"
        );
        let mut wrote = false;
        for page in first.div_ceil(PAGE)..(first + len) / PAGE {
            if self.copy_of(page) == Some(n) {
                fill(self.entry(page), n, page * PAGE - first);
                wrote = true;
            }
        }
        if wrote {
            self.mark_directory_dirty();
        }
    }

    /// [`Memory::map`] of the pages of `[address, address + len)`, up to the
    /// first that is not the title's, and what the title wrote there since
    /// they were taken goes into the arenas.
    fn ready(&mut self, address: u64, len: u64) {
        let first = address / PAGE;
        let mut end = first;
        while end * PAGE < address + len && self.map(end) {
            end += 1;
        }
        self.bring(first, end);
    }

    /// Takes the pages `[first, end)` that are in arenas from title memory
    /// where it wrote them.
    fn bring(&mut self, first: u64, end: u64) {
        // Once a frame: the builder names the same pages list after list.
        let frame = self.frame;
        if !(first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame)) {
            return;
        }
        let started = std::time::Instant::now();
        let answer = crate::watch::writes((first * PAGE) as usize, (end * PAGE) as usize, true);
        for page in first..end {
            let Some(held) = self.pages.get_mut(&page) else {
                continue;
            };
            if held.looked == frame {
                continue;
            }
            held.looked = frame;
            self.stats.looked += 1;
            let wrote = answer
                .as_ref()
                .map(|(_, w)| w.binary_search_by_key(&(page as usize), |w| w.0).map_or(0, |i| w[i].1));
            let now = answer.as_ref().map_or(1, |a| a.0);
            let stale = held.taken == 0 || wrote.is_none_or(|w| w > held.taken);
            if !stale {
                continue;
            }
            let never = std::mem::replace(&mut held.taken, now.max(1)) == 0;
            let base = held.at - held.shadow.span().0 as usize;
            let held_at = held.at;
            let chunk = held.chunk;
            let shadow = held.shadow.clone();
            // Read the whole 64 KiB page in one `copy_mapped` call instead of
            // 16 separate 4 KiB calls (16x fewer soft-page / SEH lookups).
            crate::host::copy_mapped(self.bring_buf.as_mut_ptr(), (page * PAGE) as *const u8, PAGE as usize, false);
            let mut page_changed = 0u64;
            // Held from the first piece that changes (an arena that is its own
            // CPU side keeps the page's bytes of the last refresh first,
            // `crate::shadow::arena_staging`).
            let mut writing = None;
            for piece in (0..PAGE as usize).step_by(PIECE) {
                let title: &[u8; PIECE] = self.bring_buf[piece..piece + PIECE].try_into().unwrap();
                // SAFETY: a page of an arena of ours, under the mutex.
                let ours = unsafe { std::slice::from_raw_parts_mut((held_at + piece) as *mut u8, PIECE) };
                if !never && *ours == title[..] {
                    continue;
                }
                if writing.is_none() {
                    writing = Some(shadow.arena_write(base, PAGE as usize));
                }
                page_changed += merge(title, ours, never) as u64;
            }
            drop(writing);
            self.stats.changed += page_changed * 4;
            if never {
                shadow.resend(base, base + PAGE as usize);
            }
            if never || page_changed > 0 {
                self.mark_chunk_dirty(chunk);
            }
        }
        self.stats.micros += started.elapsed().as_micros() as u64;
    }

    /// The bytes of a packed structure title memory has at `address` by now,
    /// and its first two dwords.
    fn packed_at(&self, address: u64) -> Option<(u64, u64)> {
        if address & 0xFF != 0 {
            return None;
        }
        let mut header = [0u8; 8];
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        let header = u64::from_le_bytes(header);
        Some((packed_len(header)?, header))
    }

    /// At the submission of a list whose builder dispatch was given `address`
    /// outside buffers, in the order of its copies: what title memory has
    /// there now goes up. When the dispatch is recorded it may not be there
    /// yet: the title's queue waits for its streaming. (Nothing is asked of
    /// the write watch here: the submission's asking stands.)
    fn land(&mut self, address: u64) {
        let page = address / PAGE;
        if !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize) {
            return;
        }
        let Some((len, header)) = self.packed_at(address) else {
            // Anything else: what came since its page was first taken.
            for page in page..=(address + VIEW - 1) / PAGE {
                if self.pages.get(&page).is_some_and(|h| h.born + YOUNG >= self.frame) {
                    self.take(page, 0, PAGE as usize, false);
                }
            }
            return;
        };
        if let Some(known) = self.packed.get_mut(&address) {
            let soon = known.frame + AGAIN >= self.frame;
            known.frame = self.frame;
            if known.header == header && soon {
                return;
            }
            if known.header != header {
                self.gone(address);
            }
        }
        let last = (address + len - 1) / PAGE;
        if !self.packed.contains_key(&address) {
            self.packed.insert(address, Packed { frame: self.frame, len, header });
            self.packed_order.push(address);
            for page in page..=last {
                let new = self.copy_of(page).is_none();
                if new && !self.place(page) {
                    continue;
                }
                if let Some(held) = self.pages.get_mut(&page) {
                    held.owners += 1;
                    held.theirs |= new;
                }
            }
            self.stats.packed_bytes += len;
        }
        for page in page..=last {
            let from = address.max(page * PAGE) - page * PAGE;
            let to = (address + len).min((page + 1) * PAGE) - page * PAGE;
            self.take(page, from as usize, to as usize, true);
        }
        self.stats.packed += 1;
    }

    /// A place in an arena for a page of committed title memory, at a
    /// submission: only one there is already (the list brings up the arenas
    /// it knew when it was recorded).
    fn place(&mut self, page: u64) -> bool {
        if page < 0x1_0000
            || page >= u64::from(MEMORY_PAGES) - 1
            || !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize)
            || crate::shadow::in_buffer(page * PAGE, PAGE).is_some()
        {
            return false;
        }
        let Some(fp) = self.pop_free() else {
            return false;
        };
        self.hold(page, fp);
        crate::watch::wrote(self.entry(page) as usize, 8);
        self.take(page, 0, PAGE as usize, true);
        true
    }

    /// Bytes `from..to` of `page` from title memory into its arena's page, at
    /// a submission; `whole`: sent whether they differ from those last taken
    /// or not.
    fn take(&mut self, page: u64, from: usize, to: usize, whole: bool) {
        let Some(held) = self.pages.get(&page) else { return };
        let shadow = held.shadow.clone();
        let held_at = held.at;
        let chunk = held.chunk;
        let base = held_at - shadow.span().0 as usize;
        let mut title = [0u8; PIECE];
        let mut at = from;
        let mut wrote = whole;
        while at < to {
            let n = (PIECE - at % PIECE).min(to - at);
            crate::host::copy_mapped(title.as_mut_ptr(), (page as usize * PAGE as usize + at) as *const u8, n, false);
            // SAFETY: a page of an arena of ours, under the mutex.
            let ours = unsafe { std::slice::from_raw_parts_mut((held_at + at) as *mut u8, n) };
            if *ours != title[..n] {
                let _writing = shadow.arena_write(base + at, n);
                ours.copy_from_slice(&title[..n]);
                crate::watch::wrote(held_at + at, n);
                wrote = true;
            }
            at += n;
        }
        if whole {
            shadow.resend(base + from, base + to);
        }
        if wrote {
            self.mark_chunk_dirty(chunk);
        }
    }

    /// The pages shaders found empty since the last frame.
    fn take_faults(&mut self) {
        let caps = fault_caps();
        let capped = caps.reached(self.faulted);
        // Once the fault cap is reached and shaders write to the GPU-local sink,
        // no more pages can be mapped from faults; skip scanning the shared buffer.
        if capped && self.fault_sink.is_some() {
            return;
        }
        let watching = capped && caps.watch;
        if watching {
            self.stats.watched_frames += 1;
        }
        let mut pages = Vec::new();
        for i in 1..MEMORY_FAULTS as usize {
            // SAFETY: inside the faults' mapping; the GPU may be writing,
            // a number missed now is written again next frame.
            let at = unsafe { self.faults.1.add(i) };
            // SAFETY: as above.
            let page = unsafe { at.read_volatile() };
            if page != 0 {
                pages.push(u64::from(page));
                // SAFETY: as above.
                unsafe { at.write_volatile(0) };
            }
        }
        if pages.is_empty() {
            return;
        }
        pages.sort_unstable();
        if watching {
            self.watch_faults(&pages);
            return;
        }
        let mut made = 0;
        for &page in &pages {
            if made < caps.frame
                && !caps.reached(self.faulted)
                && self.copy_of(page).is_none()
                && self.room_for_faults(caps)
                && self.map(page)
            {
                made += 1;
                self.faulted += 1;
                self.bring(page, page + 1);
            }
        }
        self.stats.faults += pages.len() as u64;
        // Each is an access that read 0 or was dropped.
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let said = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if said < 40 || said.is_multiple_of(100) {
            let some: Vec<String> = pages
                .iter()
                .step_by(pages.len().div_ceil(12))
                .map(|&p| format!("{:#x}", p * PAGE))
                .collect();
            #[cfg(feature = "diagnostics")]
            let programs = &self.programs;
            #[cfg(not(feature = "diagnostics"))]
            let programs: &[&str] = &[];
            tracing::warn!(
                frame = self.frame,
                pages = pages.len(),
                made,
                held = self.pages.len(),
                ?some,
                ?programs,
                "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); those that are the title's are there now; 0x1fffff0000 stands for every address from 128 GiB on, which lanes that do not run name too"
            );
        }
    }

    /// Whether a fault may take another page: with a cap in all above the
    /// default (or none) the last [`SPARE`] pages of [`MOST`] stay for the
    /// builder. (A page it may not have is counted and dropped as any fault
    /// [`Memory::map`] cannot place.)
    fn room_for_faults(&self, caps: FaultCaps) -> bool {
        if caps.may_take_spare() || self.pages.len() + SPARE < MOST {
            return true;
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                MOST,
                SPARE,
                "title memory by address: faults take no more pages; the last ones are kept for the structure builder"
            );
        });
        false
    }

    /// Past the cap in all with [`FaultCaps::watch`]: what the faults name
    /// is counted (pages that have no copy, of them those that are the
    /// title's, some of those); nothing is brought in.
    fn watch_faults(&mut self, pages: &[u64]) {
        let mut last = None;
        for &page in pages {
            if last == Some(page) {
                continue;
            }
            last = Some(page);
            if self.copy_of(page).is_some() {
                continue;
            }
            self.stats.watched[0] += 1;
            if !self.refused.contains(&page) && title_page(page) {
                self.stats.watched[1] += 1;
                if self.stats.watched_some.len() < 4096 {
                    self.stats.watched_some.insert(page);
                }
            }
        }
    }

    /// The structures named in a list's upload memory around `address`
    /// (instances of a top-level build: a structure's address is their last
    /// 8 bytes): the first page of each.
    fn named_in_upload(&mut self, address: u64) {
        let Some((from, len)) = crate::upload::block(address as usize) else {
            return;
        };
        self.stats.upload_scans += 1;
        self.stats.upload_scanned += len as u64;
        // SAFETY: the block is handed out and stays mapped; the title wrote
        // it before it recorded the dispatch.
        let words = unsafe { std::slice::from_raw_parts(from as *const u64, len / 8) };
        let frame = self.frame;
        let mut to_check: Vec<u64> = Vec::new();
        for &word in words {
            if word & 0xFF == 0 && (1 << 32..1 << 37).contains(&word) {
                let page = word / PAGE;
                // Skip already-mapped pages that were already looked at this
                // frame with zero heap allocation or hashing.
                if self.copy_of(page).is_none() || self.pages.get(&page).is_some_and(|h| h.looked != frame) {
                    to_check.push(page);
                }
            }
        }
        if to_check.is_empty() {
            return;
        }
        to_check.sort_unstable();
        to_check.dedup();
        for page in to_check {
            if self.map(page) {
                self.bring(page, page + 1);
            }
        }
    }

    /// A small title buffer whose results come back, if its pages are
    /// windows of title memory itself (or a copy of the buffer's own).
    fn small(&mut self, list: &HostList, start: u64, len: u64) {
        let mut at = start;
        while at < start + len {
            let page = at / PAGE;
            let n = ((page + 1) * PAGE).min(start + len) - at;
            self.map(page);
            if let Some(k) = self.copy_of(page)
                && !self.pages.contains_key(&page)
                && let Some(shadow) = self.slot_shadows.get(k).and_then(Option::as_ref)
            {
                crate::host::copy_wait::asking(crate::host::copy_wait::Asked::ByAddressSmall);
                shadow.refresh(list, at, n);
                shadow.gpu_writes(list, at, n);
                self.stats.back += 1;
            }
            at += n;
        }
    }

    /// Every copy is brought up to date when `list` is submitted, after what
    /// it deferred so far (once until a copy of the title's intervenes).
    ///
    /// Untouched static BVH arena chunks (and untouched `directory`) skip
    /// `shadow.refresh()` once outside the `DIRTY_WINDOW` frame window so
    /// `victory-submit` does not issue hundreds of 64 MiB `GetWriteWatch`
    /// kernel scans per frame over static unpacked arenas.
    fn bring_up(&self, list: &HostList, has_land: bool) {
        if has_land || self.frame <= self.directory_dirty_frame.saturating_add(DIRTY_WINDOW) {
            let (start, len) = self.directory.1.span();
            crate::host::copy_wait::asking(crate::host::copy_wait::Asked::ByAddressDirectory);
            self.directory.1.refresh(list, start, len);
        }
        for shadow in self.slot_shadows.iter().flatten() {
            let (start, len) = shadow.span();
            if crate::host::copy_wait::on() {
                use crate::host::copy_wait::Asked;
                crate::host::copy_wait::asking(if shadow.is_window() { Asked::ByAddressWindow } else { Asked::ByAddressNumbered });
            }
            shadow.refresh(list, start, len);
        }
        for chunk in &self.arena_chunks {
            if self.brought_up(chunk, has_land) {
                let (start, len) = chunk.shadow.span();
                crate::host::copy_wait::asking(crate::host::copy_wait::Asked::ArenaChunk);
                chunk.shadow.refresh(list, start, len);
            }
        }
    }

    /// Whether [`Memory::bring_up`] brings `chunk` up to date.
    fn brought_up(&self, chunk: &ArenaChunk, has_land: bool) -> bool {
        (has_land && chunk.free_pages > 0) || self.frame <= chunk.dirty_frame.saturating_add(DIRTY_WINDOW)
    }

    /// Every ten seconds or so, what was used.
    fn report(&mut self) {
        let now = std::time::Instant::now();
        let (since, frame) = *self.stats.from.get_or_insert((now, self.frame));
        if now.duration_since(since).as_secs_f64() < 10.0 {
            return;
        }
        let frames = self.frame.wrapping_sub(frame).max(1) as f64;
        let s = std::mem::take(&mut self.stats);
        let caps = fault_caps();
        let watched = if caps.watch {
            let per = s.watched_frames.max(1) as f64;
            let some: Vec<String> = s
                .watched_some
                .iter()
                .step_by(s.watched_some.len().div_ceil(12).max(1))
                .map(|&p| format!("{:#x}", p * PAGE))
                .collect();
            format!(
                "; past the cap (VICTORY_MEMORY_FAULTS_WATCH, {} frames) per frame {:.1} pages touched that had no copy, {:.1} of them the title's, {:.1} not; some of the title's {some:?}",
                s.watched_frames,
                s.watched[0] as f64 / per,
                s.watched[1] as f64 / per,
                (s.watched[0] - s.watched[1]) as f64 / per,
            )
        } else {
            String::new()
        };
        // Dispatches found done ([`ReadyMemo`]) did not come here: counted
        // with those that did. The lock's waits, by lists and by landings.
        let found = FOUND.each_ref().map(|f| f.swap(0, Ordering::Relaxed));
        let waits = WAITS.each_ref().map(|w| w.swap(0, Ordering::Relaxed));
        let memo = format!(
            "; per frame {:.1} dispatches found done without the lock, {:.1} not, {:.1} generations (VICTORY_MEMORY_READY_MEMO={}); \
             the lock waited for {:.1} times in {:.2} ms a frame by lists, {:.1} times in {:.2} ms by submissions; \
             upload memory scanned {:.1} times in {:.1} KB a frame (VICTORY_UPLOAD_SCAN_ONE={})",
            (found[0] + found[1]) as f64 / frames,
            (s.uses[0] + s.uses[1]) as f64 / frames,
            s.generations as f64 / frames,
            u8::from(ready_memo_on()),
            waits[0] as f64 / frames,
            waits[1] as f64 / 1000.0 / frames,
            waits[2] as f64 / frames,
            waits[3] as f64 / 1000.0 / frames,
            s.upload_scans as f64 / frames,
            s.upload_scanned as f64 / 1024.0 / frames,
            u8::from(crate::upload::scans_one()),
        );
        tracing::info!(
            "title memory by address: {} pages ({} MB) in {} arenas ({} pools), {} view slots in all; per frame {:.0} dispatches that read, {:.0} that build, \
             {:.1} pages that had no copy, {:.1} pages turned down, {:.1} results brought back; {:.0} pages looked at, {:.1} KB changed, \
             {:.1} packed structures ({} there), {:.2} ms; {} windows; since the last line {} KB of packed structures came and {} of them went, \
             and pages for constants {}, views written {}, others {}, upload memory {}, faults in all {} of {}; \
             copies by address {} MB in the card's memory, {} MB in the PC's (VICTORY_MEMORY_CARD_SHARE){}{}",
            self.pages.len(),
            (self.pages.len() as u64 * PAGE) >> 20,
            self.arenas.len(),
            self.arena_pools.len(),
            self.views.len(),
            (s.uses[0] + found[0]) as f64 / frames,
            (s.uses[1] + found[1]) as f64 / frames,
            s.faults as f64 / frames,
            s.unknown as f64 / frames,
            s.back as f64 / frames,
            s.looked as f64 / frames,
            s.changed as f64 / 1024.0 / frames,
            s.packed as f64 / frames,
            self.packed.len(),
            s.micros as f64 / 1000.0 / frames,
            self.windows,
            s.packed_bytes >> 10,
            s.gone,
            s.came[0],
            s.came[1],
            s.came[2],
            s.came[3],
            self.faulted,
            CapText(caps.all),
            crate::shadow::by_address_bytes()[0] >> 20,
            crate::shadow::by_address_bytes()[1] >> 20,
            memo,
            watched
        );
        self.stats.from = Some((now, self.frame));
    }
}

/// A list with this key ([`HostList::used`]) asks the builder for sizes.
const SIZES: usize = usize::MAX - (9 << 33);

/// Whether a submission that asks for the sizes of structures is waited for,
/// and landed, before the title goes on (`VICTORY_BVH_SIZES_WAIT=1`; off).
///
/// Off: it does not help. In run light-15, with it, 33 of 154 copies had the
/// slot's old size still (all of them recorded one frame after the size was
/// asked for) against 53 of 230 in light-11, 48 of 275 dynamic structures
/// were good, and the title asks in every frame, so every frame waits (109 ms
/// against 90). The title reads the slot before our submission of the asking
/// list is through, or reads it for another purpose; not known.
///
/// The title asks for a new structure's compacted size (a program of one
/// thread stores it into a small buffer), reads it a frame or two later
/// without looking whether it is there, takes memory of that size and copies
/// the structure into it. With submissions that land up to two frames late it
/// read what the slot held before, some other structure's size, and the copy
/// wrote over its neighbours: of 230 such copies of run light-11, 99 were
/// asked for two frames earlier and landed in that frame, none of those with
/// the right size.
fn sizes_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_SIZES_WAIT").is_some_and(|v| v == "1"))
}

/// Whether a dispatch of the builder is its program of a structure's size:
/// one thread, the structure's address and what to store (1: the compacted
/// size) as constants, a small title buffer to store into.
fn asks_size(written: &[u64], constants: &[u32], threads: Option<[u32; 3]>) -> bool {
    threads == Some([1, 1, 1])
        && matches!(*constants, [_, hi, 1..=3, ..] if (1..0x20).contains(&hi))
        && written.first().is_some_and(|&at| crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK))
}

/// Whether one of `lists` asks for sizes.
pub(crate) fn asked_sizes<'a>(lists: impl Iterator<Item = &'a HostList>) -> bool {
    let mut lists = lists;
    let asked = sizes_wait() && lists.any(|l| l.used(SIZES));
    if asked {
        static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() || n.is_multiple_of(100) {
            tracing::info!(n, frame = crate::frame::current(), "submissions that ask for structures' sizes, waited for");
        }
    }
    asked
}

/// Whether `page` is in the directory and the title's GPU memory
/// ([`Memory::possible`] without its notes).
fn title_page(page: u64) -> bool {
    if !in_directory(page) {
        return false;
    }
    let at = (page * PAGE) as usize;
    crate::texture::committed(at as *const u8, PAGE as usize) && crate::watch::writes(at, at + PAGE as usize, true).is_some()
}

/// Whether `page` may have an entry of its own. Not the last entry:
/// addresses past the directory read it, and it stays empty.
fn in_directory(page: u64) -> bool {
    page >= 0x1_0000 && page < u64::from(MEMORY_PAGES) - 1
}

/// [`fill`] of a page stores by address do not reach.
fn close(entry: *mut u32, n: usize, offset: u64) {
    fill(entry, n | MEMORY_READ_ONLY as usize, offset);
}

/// The offset first: a shader that sees the number sees it too.
fn fill(entry: *mut u32, n: usize, offset: u64) {
    // SAFETY: an entry of the directory, under the mutex.
    unsafe {
        entry.add(1).write_volatile(offset as u32);
        entry.write_volatile(n as u32 + 1);
    }
}

/// The bytes of a packed structure whose first two dwords these are: the
/// version (6) with the marks of a bottom level and of one that is packed,
/// and its size unpacked in 64-byte nodes.
fn packed_len(header: u64) -> Option<u64> {
    let (version, nodes) = (header as u32, header >> 32);
    let marks = version >> 16;
    // The header counts its nodes of 64 bytes without the last one: the
    // builder's own program of a structure's size stores one more.
    let len = (nodes + 1) * 64;
    (version & 0xFFFF == 6 && marks & 0x8100 == 0x8100 && nodes > 0 && len <= PACKED).then_some(len)
}

/// Puts what `title` holds into `ours` (what was last taken): the dwords that
/// differ. How many.
fn merge(title: &[u8; PIECE], ours: &mut [u8], never: bool) -> usize {
    if never {
        ours.copy_from_slice(title);
        return PIECE / 4;
    }
    if ours == title {
        return 0;
    }
    let mut changed = 0;
    for (t, o) in title.chunks_exact(4).zip(ours.chunks_exact_mut(4)) {
        if t != o {
            o.copy_from_slice(t);
            changed += 1;
        }
    }
    changed
}

/// Before a draw whose shader reads title memory by address: what its
/// root arguments name is made ready (`addresses`: its root views, of them
/// `written` those it writes; `constants`: its root constants, see the
/// module), every numbered copy
/// has its view in `heap`'s run and is brought up to date when `list` is
/// submitted. None if the host cannot hold it; the draw is then dropped.
///
/// `memo` is the list's ([`ReadyMemo`]): a call it made ready before in the
/// same generation is found done there, without the lock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ready(
    memo: &mut ReadyMemo,
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    threads: Option<[u32; 3]>,
) -> Option<Ready> {
    ready_with(ready_memo_on(), memo, list, heap, addresses, written, constants, use_, threads)
}

/// [`ready`], with the memo on or off (`on`).
#[allow(clippy::too_many_arguments)]
fn ready_with(
    on: bool,
    memo: &mut ReadyMemo,
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    threads: Option<[u32; 3]>,
) -> Option<Ready> {
    let builds = use_ != Use::Reads;
    let (list_key, heap_key) = (std::ptr::from_ref(list) as usize, std::ptr::from_ref(heap) as usize);
    if on {
        memo.key_of(addresses, written, constants, use_, threads);
        let found = memo.found(list_key, heap_key, |generation| {
            // (The generation first: what was put out with it is read after.)
            let published = GENERATION.load(Ordering::Acquire);
            let seen = FRAME_SEEN.load(Ordering::Relaxed);
            let spare = SPARE_THERE.load(Ordering::Relaxed);
            may_skip(generation, published, seen, crate::frame::current(), spare, builds)
        });
        if let Some(ready) = found {
            FOUND[usize::from(builds)].fetch_add(1, Ordering::Relaxed);
            return Some(ready);
        }
    }
    let mut guard = lock_memory(Waiter::List);
    if guard.is_none() {
        *guard = Memory::new();
    }
    let m = guard.as_mut()?;
    let made = made_ready(m, on.then_some(&mut memo.land), list, heap, addresses, written, constants, use_, threads);
    // Before the lock is let go, whatever was done or left undone.
    let generation = m.publish();
    drop(guard);
    let (ready, settled) = made?;
    if on && settled {
        memo.keep(list_key, heap_key, generation, ready);
    }
    Some(ready)
}

/// The work of [`ready`] under the lock; with it whether a second call with
/// the same arguments on the same list would do nothing more (it is then
/// kept in the list's [`ReadyMemo`]). `land`: the list's [`LandSig`] with
/// `VICTORY_MEMORY_READY_MEMO`, see [`Memory::bring_up_land`].
#[allow(clippy::too_many_arguments)]
fn made_ready(
    m: &mut Memory,
    mut land: Option<&mut Option<LandSig>>,
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    threads: Option<[u32; 3]>,
) -> Option<(Ready, bool)> {
    let quick = land.is_some();
    // A second call would do more: a packed structure's view is made ready
    // as any other view by the list's next call that names it (below).
    let mut settled = true;
    let frame = crate::frame::current();
    if m.frame != frame {
        m.frame = frame;
        m.refused.clear();
        m.take_faults();
        #[cfg(feature = "diagnostics")]
        m.programs.clear();
        m.look_again();
        m.report();
        #[cfg(feature = "diagnostics")]
        m.trace.look(frame);
    }
    #[cfg(feature = "diagnostics")]
    if use_ != Use::Reads {
        m.trace.dispatch(frame, list, addresses, written, constants, threads);
    }
    let builds = use_ != Use::Reads;
    if builds && sizes_wait() && asks_size(written, constants, threads) {
        list.first_use(SIZES);
    }
    while builds && m.free.len() < SPARE && m.pages.len() + m.free.len() < MOST && m.another() {}
    m.stats.uses[usize::from(builds)] += 1;
    #[cfg(feature = "diagnostics")]
    {
        let program = list.program_now();
        if use_ == Use::Reads {
            m.dump.walked(frame, program.as_deref(), addresses);
        }
        if let Some(program) = program {
            m.programs.insert(program);
        }
    }
    // Once per list and page named: the builder dispatches hundreds of times
    // a frame with the same arguments.
    const READ: usize = usize::MAX - 0x6d;
    let named = |kind: usize, at: u64| list.first_use(usize::MAX - (kind << 26) - (at / PAGE) as usize);
    // A title address in two constants (low dword, then bits 32 to 39), or
    // in one in 256-byte units (the builder's alone). A constant that only
    // looks like one names memory nothing reads; one that is not the title's
    // memory is refused.
    let held = |m: &Memory| m.pages.len() as u64;
    let before = held(m);
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0x1F).contains(&high)
            && c >= 0x1_0000
        {
            let at = u64::from(c) | u64::from(high) << 32;
            if named(1, at) {
                m.ready(at, 1);
            }
        }
        if builds && (0x0100_0000..0x2000_0000).contains(&c) {
            let at = u64::from(c) << 8;
            if named(1, at) {
                m.ready(at, 1);
            }
        }
    }
    let mut came = [held(m) - before, 0, 0, 0];
    for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
        let mut in_buf: Option<Option<(u64, u64)>> = None;
        let mut lookup_buf = || *in_buf.get_or_insert_with(|| crate::shadow::in_buffer(at, 1));
        // (Several structures to a page.)
        let mut packed = false;
        if builds
            && list.first_use(usize::MAX - (3 << 33) - (at >> 8) as usize)
            && lookup_buf().is_none()
            && m.possible_held(at / PAGE, quick)
        {
            // What it needs, as far as it is known now; the rest when the
            // list is submitted ([`Memory::land`]).
            if let Some((len, _)) = m.packed_at(at) {
                packed = true;
                for page in at / PAGE..=(at + len - 1) / PAGE {
                    let new = m.copy_of(page).is_none();
                    if m.map(page)
                        && new
                        && let Some(held) = m.pages.get_mut(&page)
                    {
                        held.theirs = true;
                    }
                }
                m.bring(at / PAGE, (at + len - 1) / PAGE + 1);
            }
            // Mark chunks of any already-mapped pages that `land(at)` may update
            // at submit time so `bring_up(list, true)` covers them.
            let land_end = m.packed.get(&at).map_or(VIEW, |p| p.len);
            for page in at / PAGE..=(at + land_end.saturating_sub(1)) / PAGE {
                if let Some(chunk) = m.pages.get(&page).and_then(|h| h.chunk) {
                    m.mark_chunk_dirty(Some(chunk));
                }
            }
            list.defer_host(move || {
                if let Some(m) = lock_memory(Waiter::Submission).as_mut() {
                    m.land(at);
                    // (Pages placed or given back, chunks changed.)
                    m.publish();
                }
            });
            m.bring_up_land(list, land.as_deref_mut());
        }
        if builds && written.contains(&at) && list.first_use(usize::MAX - (4 << 33) - (at >> 2 & 0x7FFF_FFFF) as usize) {
            if let Some((start, len)) = lookup_buf()
                && len <= BACK
                && use_ == (Use::Builds { back: true })
                && list.first_use(usize::MAX - (5 << 33) - (start >> 2 & 0x7FFF_FFFF) as usize)
            {
                m.small(list, start, len);
            }
            m.opens(at);
            if !packed && lookup_buf().is_none() {
                #[cfg(feature = "diagnostics")]
                {
                    let built = m.dump.built.entry(at).or_insert((frame, frame, 0));
                    (built.1, built.2) = (frame, built.2 + 1);
                }
                let before = held(m);
                m.ready(at, BUILT);
                came[1] += held(m).saturating_sub(before);
            }
        }
        if packed {
            // Its view's pages wait for the list's next call that names it
            // (`named(2, at)` was not asked): that one is not found done.
            settled = false;
            continue;
        }
        if !named(2, at) {
            continue;
        }
        let before = held(m);
        match lookup_buf() {
            Some(_) => {
                m.ready(at, 1);
                m.named_in_upload(at);
                came[3] += held(m).saturating_sub(before);
            }
            None => {
                m.ready(at, if builds { VIEW } else { PAGE });
                came[2] += held(m).saturating_sub(before);
            }
        }
    }
    for (sum, n) in m.stats.came.iter_mut().zip(came) {
        *sum += n;
    }
    let key = std::ptr::from_ref(heap) as usize;
    let (base, made, had) = match m.heaps.get(&key) {
        Some(&(base, made)) => (base, made, true),
        None => {
            // Held for the heap's life: not given back with a list's slots.
            let base = heap.dynamic(COPIES + 1)?;
            // Every slot of the run: a number shows no view of another kind.
            for n in 0..=COPIES {
                heap.null_raw_uav_at(base + n);
            }
            (base, 0, false)
        }
    };
    let view_count = m.views.len() as u32;
    if made < view_count {
        for (n, (buffer, len)) in m.views.iter().enumerate().skip(made as usize) {
            heap.raw_uav_at(base + 1 + n as u32, buffer, 0, *len);
        }
    }
    if !had || made < view_count {
        m.heaps.insert(key, (base, view_count));
    }
    // Every copy by every list that has come to by-address memory, whoever
    // numbered it: an arena another list made while this one was being
    // recorded was brought up to date by that list's submission alone, which
    // may run after this one's (structures unpacked from zeros, and then
    // written over by the arena's first upload: in frames that stream much in
    // half of them, run light-8).
    let first_read = list.first_use(READ);
    let bring_key = (m.views.len() + m.arena_chunks.len())
        .wrapping_mul(1_000_003)
        .wrapping_add(m.dirty_epoch as usize)
        & 0x7FFF_FFFF;
    if list.first_use(usize::MAX - (6 << 33) - bring_key) {
        m.bring_up(list, false);
    }
    let faults = m.faults_gpu();
    if first_read {
        if let Some((sink, _)) = &m.fault_sink {
            list.keep(sink);
        } else {
            list.keep(&m.faults.0);
        }
        #[cfg(feature = "diagnostics")]
        m.dump(list);
    }
    let directory = &m.directory.1;
    let ready = Ready {
        directory: directory.gpu(directory.span().0),
        faults,
        base,
    };
    Some((ready, settled))
}

/// `VICTORY_BVH_TRACE=1`: the sizes the builder is asked for (its program of
/// one thread that stores a structure's compacted size) and when title memory
/// has them, and the copies to a place of that size.
#[cfg(feature = "diagnostics")]
mod trace {
    use super::*;

    #[derive(Default)]
    pub(super) struct Trace {
        /// Frame, where the size goes, the structure, what title memory had.
        asked: Vec<(u64, u64, u64, u64)>,
        /// By structure, what its size was when last seen to change.
        sizes: HashMap<u64, (u64, u64)>,
        said: u32,
    }

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1"))
    }

    fn value(at: u64) -> u64 {
        let mut b = [0u8; 8];
        crate::host::copy_mapped(b.as_mut_ptr(), at as *const u8, 8, false);
        u64::from_le_bytes(b)
    }

    impl Trace {
        fn say(&mut self, text: String) {
            self.said += 1;
            if self.said < 6000 {
                tracing::info!("bvh trace: {text}");
            }
        }

        pub(super) fn look(&mut self, frame: u64) {
            if !on() {
                return;
            }
            let mut gone = Vec::new();
            for i in 0..self.asked.len() {
                let (then, at, structure, was) = self.asked[i];
                let now = value(at);
                if now != was {
                    self.sizes.insert(structure, (now, frame));
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: {was:#x} -> {now:#x}"));
                } else if frame > then + 60 {
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: still {was:#x}"));
                }
            }
            for i in gone.into_iter().rev() {
                self.asked.swap_remove(i);
            }
        }

        pub(super) fn dispatch(
            &mut self,
            frame: u64,
            list: &HostList,
            addresses: &[u64],
            written: &[u64],
            constants: &[u32],
            threads: Option<[u32; 3]>,
        ) {
            if !on() {
                return;
            }
            let _ = addresses;
            let list = std::ptr::from_ref(list) as usize & 0xFFFF_FFFF;
            if threads == Some([1, 1, 1])
                && let [lo, hi, mode, ..] = *constants
                && (1..=3).contains(&mode)
                && hi < 0x20
                && let Some(&at) = written.first()
                && crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK)
            {
                let structure = u64::from(lo) | u64::from(hi) << 32;
                let was = value(at);
                // Answered at the builder's call (`VICTORY_BVH_SIZE_ANSWER`):
                // the slot holds ours, and the builder's store is kept out.
                let held = mode == 1 && crate::bvh_sizes::holds(at);
                let note = if held { " (answered at the builder's call)" } else { "" };
                self.say(format!("frame {frame} list {list:x}: asks mode {mode} of {structure:#x} to {at:#x}, there {was:#x}{note}"));
                if mode == 1 && !held {
                    self.asked.push((frame, at, structure, was));
                }
            } else if threads == Some([32, 1, 1])
                && let [from, to] = *written
                && [from, to].iter().all(|&a| a >= 1 << 32 && crate::shadow::in_buffer(a, 1).is_none())
            {
                let known = self.sizes.get(&from).copied();
                self.say(format!("frame {frame} list {list:x}: copies {from:#x} to {to:#x} constants {:x?}, its size was {known:x?}", &constants[..constants.len().min(4)]));
            }
        }
    }
}

/// `VICTORY_MEMORY_DUMP=<folder>`: whenever a file `go` appears there, the
/// arenas as the card holds them are copied out and written into
/// `<folder>/dump-<frame>/`: `arena-<n>.bin` for every arena and `pages.txt`;
/// then `go` is deleted, so a later `go` makes another dump (any number of
/// times in a run). To look at the structures offline.
///
/// `pages.txt`, a line each:
///
/// - `walked <address>`: every address the reading programs were given in
///   the last [`dump::RECENT`] frames before the dump;
/// - `built <address> <first frame> <last frame> <times>`: views the builder
///   was given to write outside buffers;
/// - `packed <address> <bytes> <frame>`: packed structures known;
/// - `frame <n>`;
/// - `faults <pages taken from faults so far> <cap in all, 0: none>`;
/// - `reader <program> <address>...`: per reading program of those frames,
///   the addresses it was given (blanks in its name made `_`);
/// - `<title page address> <arena> <offset in the arena>`: every page held
///   in an arena, by address;
/// - `buffer <title page address> <copy> <offset in the copy>`: every page
///   the directory gives a title buffer's copy (`<copy>` the directory's
///   number of it, its view slot + 1), and `window <title page address>
///   <copy>` for windows of title memory outside buffers;
/// - `buffer_source <copy> <shared|cpu|title|none> <start> <bytes>` per
///   title buffer's copy with pages in the directory: its bytes are in
///   `buffer-<copy>.bin` (copies of at most [`dump::BUFFER_MOST`] bytes,
///   [`dump::BUFFERS_ALL`] in all), read from its CPU side when the dump
///   is asked (`crate::shadow::Shadow::side_bytes` says what that side is),
///   not copied on the card with the arenas; `none`: not written.
///
/// All arenas are copied in one list, so at one point in time, when buffers
/// for all can be had (some 30 arenas: 2 GB of the PC's memory, given back
/// once written). When they cannot, the rest are copied in later frames,
/// and the log line says the arenas are not all of one frame. The files are
/// written on a thread of their own once the copies have run.
#[cfg(feature = "diagnostics")]
mod dump {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::Interface as _;

    /// Frames whose reading programs' addresses are kept for the dump.
    pub(super) const RECENT: usize = 8;
    /// Addresses kept of a program in a frame, at most.
    const PER_PROGRAM: usize = 256;
    /// Frames after the last copy before its buffers are read (the copies
    /// have run by then), and the least time.
    const SETTLE: u64 = 12;
    const SETTLE_TIME: std::time::Duration = std::time::Duration::from_millis(500);
    /// Frames in which no buffer for a copy could be had before the dump is
    /// written with what it has.
    const GIVE_UP: u64 = 120;
    /// The most bytes of a title buffer's copy written out, and of all.
    pub(super) const BUFFER_MOST: u64 = 4 << 20;
    pub(super) const BUFFERS_ALL: usize = 256 << 20;

    /// A dump on its way: the arenas of its first frame, the copies made.
    struct Copies {
        into: std::path::PathBuf,
        text: String,
        arenas: Vec<Arc<Shadow>>,
        made: Vec<(ID3D12Resource, usize)>,
        /// Title buffers' copies by their number, and their bytes.
        buffers: Vec<(usize, Vec<u8>)>,
        /// The frame of `text`, and that of the last copies.
        frames: (u64, u64),
        last_copy: std::time::Instant,
        /// The frame copies were last tried in, and how many frames tried
        /// had no buffer for one.
        tried: Option<u64>,
        short: u64,
    }

    #[derive(Default)]
    pub(super) struct Dump {
        /// Per frame of the last [`RECENT`]: the addresses each reading
        /// program was given.
        recent: VecDeque<(u64, BTreeMap<String, BTreeSet<u64>>)>,
        /// Views the builder was given to write outside buffers: the first
        /// and the last frame, how often.
        pub(super) built: BTreeMap<u64, (u64, u64, u64)>,
        copies: Option<Copies>,
        /// The frame `go` was last looked for in.
        looked: u64,
        /// While a dump's files are being written.
        writing: Arc<AtomicBool>,
    }

    impl Dump {
        /// A reading program (`program`, if the list knows it) was given
        /// `addresses` in `frame`.
        pub(super) fn walked(&mut self, frame: u64, program: Option<&str>, addresses: &[u64]) {
            if folder().is_none() {
                return;
            }
            if self.recent.back().is_none_or(|r| r.0 != frame) {
                self.recent.push_back((frame, BTreeMap::new()));
                while self.recent.len() > RECENT {
                    self.recent.pop_front();
                }
            }
            let Some((_, readers)) = self.recent.back_mut() else { return };
            // (Some 16 reading dispatches a frame.)
            let set = readers.entry(program.unwrap_or("?").to_owned()).or_default();
            for &a in addresses {
                if set.len() >= PER_PROGRAM {
                    break;
                }
                set.insert(a);
            }
        }
    }

    fn folder() -> Option<&'static std::path::PathBuf> {
        static FOLDER: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        FOLDER.get_or_init(|| std::env::var_os("VICTORY_MEMORY_DUMP").map(Into::into)).as_ref()
    }

    fn turn(buffer: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: the same pointer, not counted; the barrier is
                    // used while the buffer lives.
                    pResource: unsafe { std::mem::transmute_copy(buffer) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    /// What the writing thread is handed.
    struct Out {
        into: std::path::PathBuf,
        go: std::path::PathBuf,
        text: String,
        /// The copies, arena 0 first, and their mappings.
        made: Vec<(ID3D12Resource, usize)>,
        buffers: Vec<(usize, Vec<u8>)>,
        arenas: usize,
        frames: (u64, u64),
        writing: Arc<AtomicBool>,
    }

    // SAFETY: the buffers are only read through their mappings and let go;
    // the copies into them ran frames ago and nothing else uses them.
    unsafe impl Send for Out {}

    impl Out {
        fn write(self) {
            let started = std::time::Instant::now();
            let mut failed = None;
            if let Err(e) = std::fs::create_dir_all(&self.into) {
                failed = Some(e);
            } else {
                if let Err(e) = std::fs::write(self.into.join("pages.txt"), &self.text) {
                    failed = Some(e);
                }
                for (n, (_, data)) in self.made.iter().enumerate() {
                    // SAFETY: a mapping of a copy of an arena, ARENA bytes;
                    // the copy ran frames ago.
                    let bytes = unsafe { std::slice::from_raw_parts(*data as *const u8, ARENA as usize) };
                    if let Err(e) = std::fs::write(self.into.join(format!("arena-{n}.bin")), bytes) {
                        failed = Some(e);
                    }
                }
                for (n, bytes) in &self.buffers {
                    if let Err(e) = std::fs::write(self.into.join(format!("buffer-{n}.bin")), bytes) {
                        failed = Some(e);
                    }
                }
            }
            let written = self.made.len();
            drop(self.made);
            let _ = std::fs::remove_file(&self.go);
            let folder = self.into.display();
            let ms = started.elapsed().as_millis();
            if let Some(error) = failed {
                tracing::warn!(%error, %folder, "title memory by address: the arenas could not all be written out");
            }
            if written == self.arenas && self.frames.0 == self.frames.1 {
                tracing::info!(arenas = written, frame = self.frames.0, %folder, ms, "title memory by address: the arenas are written out");
            } else {
                tracing::info!(
                    arenas = written,
                    of = self.arenas,
                    first_frame = self.frames.0,
                    last_frame = self.frames.1,
                    %folder,
                    ms,
                    "title memory by address: the arenas are written out; they are not all of one frame (buffers for all at once could not be had, the rest were copied in later frames; arenas past the last written are missing)"
                );
            }
            self.writing.store(false, Ordering::Release);
        }
    }

    impl Memory {
        /// At a list's first use: once a frame whether `go` is there; then
        /// the copies are recorded into this list (and, when buffers for all
        /// could not be had, into later ones); once they have run, the files
        /// are written.
        pub(super) fn dump(&mut self, list: &HostList) {
            let Some(folder) = folder() else { return };
            if self.dump.copies.is_some() {
                self.dump_more(list);
                return;
            }
            if self.dump.writing.load(Ordering::Acquire) || self.dump.looked == self.frame {
                return;
            }
            self.dump.looked = self.frame;
            if !folder.join("go").exists() {
                return;
            }
            let into = folder.join(format!("dump-{}", self.frame));
            let mut text = self.pages_text();
            let buffers = self.buffers_text(&mut text);
            let arenas: Vec<Arc<Shadow>> = self.arenas.iter().map(|a| a.0.clone()).collect();
            tracing::info!(
                frame = self.frame,
                arenas = arenas.len(),
                folder = %into.display(),
                "title memory by address: a dump is asked for (VICTORY_MEMORY_DUMP); the arenas are copied"
            );
            self.dump.copies = Some(Copies {
                into,
                text,
                arenas,
                made: Vec::new(),
                buffers,
                frames: (self.frame, self.frame),
                last_copy: std::time::Instant::now(),
                tried: None,
                short: 0,
            });
            self.dump_more(list);
        }

        /// The next step of the dump on its way.
        fn dump_more(&mut self, list: &HostList) {
            let Some(mut c) = self.dump.copies.take() else { return };
            if c.made.len() < c.arenas.len() && c.short < GIVE_UP {
                // One try a frame (at the frame's first list that comes here).
                if c.tried != Some(self.frame) {
                    c.tried = Some(self.frame);
                    copy_some(list, &mut c, self.frame);
                }
                self.dump.copies = Some(c);
                return;
            }
            if self.frame < c.frames.1 + SETTLE || c.last_copy.elapsed() < SETTLE_TIME {
                self.dump.copies = Some(c);
                return;
            }
            let Some(folder) = folder() else { return };
            let out = Out {
                into: c.into,
                go: folder.join("go"),
                text: c.text,
                made: c.made,
                buffers: c.buffers,
                arenas: c.arenas.len(),
                frames: c.frames,
                writing: self.dump.writing.clone(),
            };
            self.dump.writing.store(true, Ordering::Release);
            // Off the render thread; written here if no thread can be had.
            let out = std::sync::Arc::new(Mutex::new(Some(out)));
            let theirs = out.clone();
            let spawned = std::thread::Builder::new().name("victory-memory-dump".into()).spawn(move || {
                if let Some(out) = theirs.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    out.write();
                }
            });
            if spawned.is_err()
                && let Some(out) = out.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                out.write();
            }
        }

        /// `pages.txt` of what is held now.
        fn pages_text(&self) -> String {
            let mut text = String::new();
            let mut walked = BTreeSet::new();
            let mut readers: BTreeMap<&str, BTreeSet<u64>> = BTreeMap::new();
            for (_, frame) in &self.dump.recent {
                for (program, addresses) in frame {
                    walked.extend(addresses.iter().copied());
                    readers.entry(program.as_str()).or_default().extend(addresses.iter().copied());
                }
            }
            for a in &walked {
                let _ = writeln!(text, "walked {a:#x}");
            }
            for (a, (first, last, n)) in &self.dump.built {
                let _ = writeln!(text, "built {a:#x} {first} {last} {n}");
            }
            let mut packed: Vec<(&u64, &Packed)> = self.packed.iter().collect();
            packed.sort_unstable_by_key(|p| *p.0);
            for (a, p) in packed {
                let _ = writeln!(text, "packed {a:#x} {} {}", p.len, p.frame);
            }
            let _ = writeln!(text, "frame {}", self.frame);
            let _ = writeln!(text, "faults {} {}", self.faulted, fault_caps().all.unwrap_or(0));
            for (program, addresses) in &readers {
                let name: String = program.chars().map(|c| if c.is_whitespace() { '_' } else { c }).collect();
                let _ = write!(text, "reader {name}");
                for a in addresses {
                    let _ = write!(text, " {a:#x}");
                }
                text.push('\n');
            }
            // Arenas by their CPU address.
            let mut starts: Vec<(usize, usize)> = self.arenas.iter().enumerate().map(|(n, a)| (a.1, n)).collect();
            starts.sort_unstable();
            let mut pages: Vec<(u64, usize)> = self.pages.iter().map(|(&page, held)| (page, held.at)).collect();
            pages.sort_unstable();
            for (page, at) in pages {
                let i = starts.partition_point(|s| s.0 <= at);
                if let Some(&(start, n)) = i.checked_sub(1).map(|i| &starts[i])
                    && at < start + ARENA as usize
                {
                    let _ = writeln!(text, "{:#x} {n} {:#x}", page * PAGE, at - start);
                }
            }
            text
        }

        /// The directory's pages in title buffers' copies and windows, into
        /// `text` (see the module); the bytes of the copies written out.
        fn buffers_text(&self, text: &mut String) -> Vec<(usize, Vec<u8>)> {
            let arenas: BTreeSet<usize> = self.arenas.iter().map(|a| Arc::as_ptr(&a.0) as usize).collect();
            let mut out = Vec::new();
            let mut all = 0;
            for (n, shadow) in self.slot_shadows.iter().enumerate() {
                let Some(shadow) = shadow else { continue };
                if arenas.contains(&(Arc::as_ptr(shadow) as usize)) {
                    continue;
                }
                let (number, window) = (n + 1, shadow.is_window());
                let (start, len) = shadow.span();
                let mut any = false;
                let mut page = start / PAGE;
                while page * PAGE < start + len && page < u64::from(MEMORY_PAGES) {
                    if self.copy_of(page) == Some(n) {
                        any = true;
                        if window {
                            let _ = writeln!(text, "window {:#x} {number}", page * PAGE);
                        } else {
                            // SAFETY: an entry of the directory (`copy_of` found it).
                            let offset = unsafe { self.entry(page).add(1).read() };
                            let _ = writeln!(text, "buffer {:#x} {number} {offset:#x}", page * PAGE);
                        }
                    }
                    page += 1;
                }
                if window || !any {
                    continue;
                }
                match (all < BUFFERS_ALL).then(|| shadow.side_bytes(BUFFER_MOST)).flatten() {
                    Some((bytes, kind)) => {
                        all += bytes.len();
                        let _ = writeln!(text, "buffer_source {number} {kind} {start:#x} {len:#x}");
                        out.push((number, bytes));
                    }
                    None => {
                        let _ = writeln!(text, "buffer_source {number} none {start:#x} {len:#x}");
                    }
                }
            }
            out
        }
    }

    /// Copies of as many of the arenas not copied yet as there are buffers
    /// for, recorded into `list` (at its first use of memory by address:
    /// before anything in it uses an arena).
    fn copy_some(list: &HostList, c: &mut Copies, frame: u64) {
        let Some(host) = host() else { return };
        let mut group = Vec::new();
        for shadow in &c.arenas[c.made.len()..] {
            let Some((to, data)) = host.shared_buffer(ARENA) else { break };
            crate::host::name(&to, || "title memory by address: a dump's copy of an arena".into());
            group.push((shadow.clone(), to, data as usize));
        }
        if group.is_empty() {
            c.short += 1;
            return;
        }
        // Each buffer once (the arenas of the pool share theirs).
        let mut sources: Vec<&ID3D12Resource> = Vec::new();
        for (shadow, _, _) in &group {
            if !sources.iter().any(|s| s.as_raw() == shadow.buffer.as_raw()) {
                sources.push(&shadow.buffer);
            }
        }
        let to_copy: Vec<_> = sources.iter().map(|b| turn(b, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)).collect();
        let back: Vec<_> = sources.iter().map(|b| turn(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)).collect();
        // SAFETY: an open list; live buffers of those sizes. The list has
        // not used the arenas yet.
        unsafe {
            list.list.ResourceBarrier(&to_copy);
            for (shadow, to, _) in &group {
                list.list.CopyBufferRegion(to, 0, &shadow.buffer, shadow.card_offset(), ARENA);
            }
            list.list.ResourceBarrier(&back);
        }
        for (_, to, data) in group {
            list.keep(&to);
            c.made.push((to, data));
        }
        c.frames.1 = frame;
        c.last_copy = std::time::Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piece_takes_what_changed() {
        let mut title = [7u8; PIECE];
        let mut ours = vec![0u8; PIECE];
        assert_eq!(merge(&title, &mut ours, true), PIECE / 4);
        assert_eq!(ours, title);
        assert_eq!(merge(&title, &mut ours, false), 0);
        // A dword of it.
        title[41] = 8;
        assert_eq!(merge(&title, &mut ours, false), 1);
        assert_eq!(ours, title);
    }

    #[test]
    fn fault_caps_read_their_settings() {
        assert_eq!(FaultCaps::parse(None, None, None), FaultCaps::DEFAULT);
        assert_eq!(FaultCaps::DEFAULT, FaultCaps { frame: 128, all: Some(2048), watch: false });
        let caps = FaultCaps::parse(Some("0"), Some("0"), Some("1"));
        assert_eq!(caps, FaultCaps { frame: 1, all: None, watch: true });
        assert!(!caps.reached(usize::MAX) && !caps.may_take_spare());
        let caps = FaultCaps::parse(Some(" 8192 "), Some("512"), Some("0"));
        assert_eq!(caps, FaultCaps { frame: 512, all: Some(8192), watch: false });
        assert!(caps.reached(8192) && !caps.reached(8191) && !caps.may_take_spare());
        // Not decimal: the defaults.
        assert_eq!(FaultCaps::parse(Some("0x10"), Some("many"), Some("yes")), FaultCaps::DEFAULT);
        assert!(FaultCaps::DEFAULT.may_take_spare() && FaultCaps::parse(Some("100"), None, None).may_take_spare());
        assert_eq!(format!("{} {}", CapText(Some(2048)), CapText(None)), "2048 no cap");
    }

    /// A call made ready before in the same list, view heap and generation
    /// is found done; one that differs in any of them, or in any argument,
    /// is not.
    #[test]
    fn a_dispatch_named_before_is_found_done() {
        let ready = Ready { directory: 0x100, faults: 0x200, base: 7 };
        let (list, heap, generation) = (0x1000, 0x2000, 5);
        let builds = Use::Builds { back: true };
        let threads = Some([32, 1, 1]);
        let (addresses, written, constants) = ([0x10_0000_0000u64, 0x10_0001_0000], [0x10_0001_0000u64], [1u32, 2, 3]);
        let mut memo = ReadyMemo::default();
        let now = |g: u64| move |memoised: u64| memoised == g;
        memo.key_of(&addresses, &written, &constants, builds, threads);
        assert_eq!(memo.found(list, heap, now(generation)), None, "nothing known at first");
        memo.keep(list, heap, generation, ready);
        assert_eq!(memo.found(list, heap, now(generation)), Some(ready));
        // Another generation, list or heap.
        assert_eq!(memo.found(list, heap, now(generation + 1)), None);
        assert_eq!(memo.found(list + 8, heap, now(generation)), None);
        assert_eq!(memo.found(list, heap + 8, now(generation)), None);
        // Other arguments.
        let others: [(&[u64], &[u64], &[u32], Use, Option<[u32; 3]>); 8] = [
            (&addresses, &written, &[1, 2, 4], builds, threads),
            (&addresses, &written, &[1, 2], builds, threads),
            (&addresses, &written, &[1, 2, 3, 0], builds, threads),
            (&addresses[..1], &written, &constants, builds, threads),
            (&addresses, &[], &constants, builds, threads),
            (&addresses, &written, &constants, Use::Builds { back: false }, threads),
            (&addresses, &written, &constants, Use::Reads, threads),
            (&addresses, &written, &constants, builds, Some([1, 1, 1])),
        ];
        for (a, w, c, u, t) in others {
            memo.key_of(a, w, c, u, t);
            assert_eq!(memo.found(list, heap, now(generation)), None, "{a:x?} {w:x?} {c:?} {t:?}");
        }
        // (An address moved from the written list to the others is another
        // call too.)
        memo.key_of(&[0x10_0000_0000], &[0x10_0001_0000], &constants, builds, threads);
        assert_eq!(memo.found(list, heap, now(generation)), None);
        memo.key_of(&addresses, &written, &constants, builds, threads);
        assert_eq!(memo.found(list, heap, now(generation)), Some(ready), "still known");
        // Kept in another generation: what was known before is gone.
        memo.key_of(&addresses, &written, &[9], builds, threads);
        memo.keep(list, heap, generation + 1, ready);
        assert_eq!(memo.found(list, heap, now(generation + 1)), Some(ready));
        memo.key_of(&addresses, &written, &constants, builds, threads);
        assert_eq!(memo.found(list, heap, now(generation + 1)), None);
        memo.forget();
        memo.key_of(&addresses, &written, &[9], builds, threads);
        assert_eq!(memo.found(list, heap, now(generation + 1)), None, "forgotten");
    }

    /// A frame's upkeep is done by a call under the lock: until one has done
    /// it, nothing is found done; nor a dispatch that builds while the spare
    /// pages are short (it would make an arena first).
    #[test]
    fn the_frames_first_dispatch_is_never_found_done() {
        assert!(may_skip(4, 4, 10, 10, true, true));
        assert!(!may_skip(4, 4, 10, 11, true, true), "a new frame");
        assert!(!may_skip(4, 4, 10, 11, true, false), "a new frame");
        assert!(!may_skip(4, 5, 10, 10, true, true), "another generation");
        assert!(!may_skip(4, 4, 10, 10, false, true), "spare pages short");
        assert!(may_skip(4, 4, 10, 10, false, false), "a dispatch that only reads makes no arena");
    }

    /// Whatever a second call would find otherwise is another generation.
    #[test]
    fn a_new_view_or_dirty_chunk_is_another_generation() {
        let base = Published { frame: 3, views: 2, chunks: 1, arenas: 1, dirty_epoch: 9, sink: false, heaps: 1, open: 0, windows: 0 };
        let mut last = None;
        assert!(another_generation(&mut last, base), "the first");
        assert!(!another_generation(&mut last, base), "nothing changed");
        let changes = [
            Published { frame: 4, ..base },
            Published { views: 3, ..base },
            Published { chunks: 2, ..base },
            Published { arenas: 2, ..base },
            Published { dirty_epoch: 10, ..base },
            Published { sink: true, ..base },
            Published { heaps: 2, ..base },
            Published { open: 1, ..base },
            Published { windows: 1, ..base },
        ];
        for change in changes {
            let mut last = Some(base);
            assert!(another_generation(&mut last, change), "{change:?}");
            assert_eq!(last, Some(change));
            assert!(!another_generation(&mut last, change));
        }
    }

    /// With the memo on, every call gives what it gives with it off; a
    /// repeated call is found done. (Calls that only read, at addresses
    /// that are not the title's: no arena is made.)
    #[test]
    fn the_memo_gives_what_the_lock_gives() {
        let Some(host) = host() else { return };
        let Some(heap) = HostHeap::new(false, 16) else { return };
        let (Ok(on_list), Ok(off_list)) = (host.new_list(), host.new_list()) else { return };
        let (mut on, mut off) = (ReadyMemo::default(), ReadyMemo::default());
        let calls: [(&[u64], &[u32]); 7] = [
            (&[], &[1, 2]),
            (&[], &[3, 4]),
            (&[], &[1, 2]),
            (&[], &[1, 2]),
            (&[0x1f_ffff_0000], &[1, 2]),
            (&[0x1f_ffff_0000], &[1, 2]),
            (&[], &[3, 4]),
        ];
        for (addresses, constants) in calls {
            let with = ready_with(true, &mut on, &on_list, &heap, addresses, &[], constants, Use::Reads, Some([8, 8, 1]));
            let without = ready_with(false, &mut off, &off_list, &heap, addresses, &[], constants, Use::Reads, Some([8, 8, 1]));
            assert_eq!(with, without, "{addresses:x?} {constants:?}");
        }
        assert!(off.is_empty(), "nothing kept with the memo off");
        // Both lists declared the same.
        const READ: usize = usize::MAX - 0x6d;
        assert_eq!(on_list.used(READ), off_list.used(READ));
        on_list.close();
        off_list.close();
    }

    #[test]
    fn a_packed_structure_is_known_by_its_header() {
        let header = |version: u32, nodes: u32| u64::from(version) | u64::from(nodes) << 32;
        assert_eq!(packed_len(header(0x8102_0006, 0x9a1a)), Some(0x9a1b * 64));
        // Unpacked, a top level, another version, no size, too big.
        assert_eq!(packed_len(header(0x8002_0006, 0x9a1a)), None);
        assert_eq!(packed_len(header(0x0000_0006, 5)), None);
        assert_eq!(packed_len(header(0x8102_0007, 5)), None);
        assert_eq!(packed_len(header(0x8102_0006, 0)), None);
        assert_eq!(packed_len(header(0x8102_0006, 1 << 21)), None);
    }

    #[test]
    fn reserved_arena_pool_maps_chunks_and_copies_roundtrip() {
        use windows::core::Interface;
        let Some(host) = host() else { return };
        let Some(reserved) = host.reserved_uav_buffer(ARENA_POOL_BYTES) else { return };
        // Map chunk 0 (offset 0), chunk 1 (offset 64 MiB), and chunk 20 (offset 1280 MiB)
        // with 64 KiB heaps, then verify both `CopyBufferRegion` and root-UAV scatter writes
        // (`send.rs` style `SetComputeRootUnorderedAccessView(base + card_offset)`).
        let chunk = 64u64 << 10;
        let off0 = 0u64;
        let off1 = ARENA;
        let off20 = 20 * ARENA;
        let heap0 = host.map_buffer_tiles(&reserved, off0, chunk).expect("chunk 0 tiles");
        let heap1 = host.map_buffer_tiles(&reserved, off1, chunk).expect("chunk 1 tiles");
        let heap20 = host.map_buffer_tiles(&reserved, off20, chunk).expect("chunk 20 tiles");
        let (src, src_ptr) = host.shared_buffer(256).expect("upload");
        let (dst, dst_ptr) = host.shared_buffer(256).expect("readback");
        const WRITE_SHADER: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    card.Store(0u, 0xCAFEBABEu);
    card.Store(4u, 0x12345678u);
}
"#;
        let code = crate::host::compile(WRITE_SHADER, windows::core::s!("main"), windows::core::s!("cs_5_1")).expect("compile");
        // SAFETY: fresh 256-byte mappings.
        unsafe {
            std::ptr::write_bytes(src_ptr, 0xA5, 64);
            std::ptr::write_bytes(src_ptr.add(64), 0x5A, 64);
            std::ptr::write_bytes(dst_ptr, 0, 256);
        }
        // SAFETY: live device, queue, and mapped reserved buffer tiles.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            let alloc: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList =
                host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            list.CopyBufferRegion(&reserved, off0, &src, 0, 64);
            list.CopyBufferRegion(&reserved, off1, &src, 64, 64);
            let make_barrier = |before, after| D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(Some(reserved.clone())),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: before,
                        StateAfter: after,
                    }),
                },
            };
            let mut b1 = make_barrier(D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
            list.ResourceBarrier(&[b1.clone()]);
            std::mem::ManuallyDrop::drop(&mut (*b1.Anonymous.Transition).pResource);
            std::mem::ManuallyDrop::drop(&mut b1.Anonymous.Transition);

            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootUnorderedAccessView(0, reserved.GetGPUVirtualAddress() + off1);
            list.Dispatch(1, 1, 1);
            list.SetComputeRootUnorderedAccessView(0, reserved.GetGPUVirtualAddress() + off20);
            list.Dispatch(1, 1, 1);

            let mut b2 = make_barrier(D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
            list.ResourceBarrier(&[b2.clone()]);
            std::mem::ManuallyDrop::drop(&mut (*b2.Anonymous.Transition).pResource);
            std::mem::ManuallyDrop::drop(&mut b2.Anonymous.Transition);

            list.CopyBufferRegion(&dst, 0, &reserved, off0, 64);
            list.CopyBufferRegion(&dst, 64, &reserved, off1, 64);
            list.CopyBufferRegion(&dst, 128, &reserved, off20, 64);
            list.Close().unwrap();
            let cmd: ID3D12CommandList = list.cast().unwrap();
            host.queue().ExecuteCommandLists(&[Some(cmd)]);
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            host.queue().Signal(&fence, 1).unwrap();
            if fence.GetCompletedValue() < 1 {
                fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
            }
            let out = std::slice::from_raw_parts(dst_ptr, 192);
            assert!(out[..64].iter().all(|&b| b == 0xA5), "chunk 0 copy mismatch");
            assert_eq!(u32::from_le_bytes(out[64..68].try_into().unwrap()), 0xCAFEBABE, "chunk 1 root UAV scatter word 0");
            assert_eq!(u32::from_le_bytes(out[68..72].try_into().unwrap()), 0x12345678, "chunk 1 root UAV scatter word 1");
            assert!(out[72..128].iter().all(|&b| b == 0x5A), "chunk 1 copy tail mismatch");
            assert_eq!(u32::from_le_bytes(out[128..132].try_into().unwrap()), 0xCAFEBABE, "chunk 20 root UAV scatter word 0");
            assert_eq!(u32::from_le_bytes(out[132..136].try_into().unwrap()), 0x12345678, "chunk 20 root UAV scatter word 1");
        }
        drop((heap0, heap1, heap20, reserved));
    }
}
