//! Hardware ray tracing (`VICTORY_HW_RT=1`): the memory of structures and of
//! decoded inputs, cut from big blocks made ahead.
//!
//! Every new structure and every decoded input had a committed buffer of its
//! own, made on the thread that translates the builder's list: 8.3 ms a frame
//! in the coffee shop and 19.7 ms in the quick cuts, single ones up to 58 ms
//! (`cpu-scenes.md`, run ab34-replace-1). Here a [`Blocks`] keeps big buffers
//! (64 MB of structures in the acceleration-structure state, 32 MB of upload
//! memory for decoded inputs) and cuts ranges from them (best fit, 256-byte
//! aligned; a range given back joins its neighbours). A thread of its own
//! keeps one block spare ahead of need; a block is made on the asking thread
//! only when none is spare, and counted. A block wholly free again goes once
//! another is free or spare.
//!
//! A range is given back when its [`Placed`] goes: hold it where the card
//! may still read it (a list until its reset, a structure retired past the
//! fences), as a buffer of its own was.
//!
//! What is too big for a block (a quarter of one) gets a buffer of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// The alignment of every range: D3D12's of structures (and enough for any
/// index or vertex format).
pub(super) const ALIGN: u64 = 256;

/// What a [`Blocks`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// Acceleration structures: the card's memory, unordered access, made
    /// and kept in the acceleration-structure state (the state they may
    /// never leave).
    Structures,
    /// Decoded inputs: upload memory, read by the builds, written once by
    /// the CPU through a mapping kept for the block's life.
    Inputs,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Structures => "structures",
            Kind::Inputs => "decoded inputs",
        }
    }
}

/// Ranges free in one block: by offset (to join neighbours) and by length
/// (best fit).
#[derive(Debug, Default)]
pub(super) struct Free {
    by_offset: BTreeMap<u64, u64>,
    by_length: BTreeSet<(u64, u64)>,
}

impl Free {
    pub(super) fn whole(bytes: u64) -> Self {
        let mut f = Free::default();
        f.insert(0, bytes);
        f
    }

    fn insert(&mut self, offset: u64, len: u64) {
        self.by_offset.insert(offset, len);
        self.by_length.insert((len, offset));
    }

    fn remove(&mut self, offset: u64, len: u64) {
        self.by_offset.remove(&offset);
        self.by_length.remove(&(len, offset));
    }

    /// The smallest free range of at least `len`: its length.
    pub(super) fn best(&self, len: u64) -> Option<u64> {
        self.by_length.range((len, 0)..).next().map(|&(l, _)| l)
    }

    /// `len` bytes taken from the smallest free range that holds them: the
    /// offset.
    pub(super) fn take(&mut self, len: u64) -> Option<u64> {
        let &(l, offset) = self.by_length.range((len, 0)..).next()?;
        self.remove(offset, l);
        if l > len {
            self.insert(offset + len, l - len);
        }
        Some(offset)
    }

    /// `len` bytes at `offset` given back, joined with free neighbours.
    pub(super) fn give(&mut self, mut offset: u64, mut len: u64) {
        if let Some((&p, &pl)) = self.by_offset.range(..offset).next_back()
            && p + pl == offset
        {
            self.remove(p, pl);
            offset = p;
            len += pl;
        }
        if let Some(&nl) = self.by_offset.get(&(offset + len)) {
            self.remove(offset + len, nl);
            len += nl;
        }
        self.insert(offset, len);
    }

    /// Whether the whole of `bytes` is free.
    pub(super) fn is_whole(&self, bytes: u64) -> bool {
        self.by_offset.len() == 1 && self.by_offset.get(&0) == Some(&bytes)
    }
}

/// A block's buffer: its resource, the card's and (inputs) the CPU's
/// address of its start.
struct Made {
    resource: ID3D12Resource,
    gpu: u64,
    cpu: usize,
}

struct Block {
    id: u64,
    made: Made,
    free: Free,
}

#[derive(Default)]
struct State {
    blocks: Vec<Block>,
    spare: Vec<Made>,
    next_id: u64,
    /// Set when the asking thread took the spare: the maker makes another.
    want: bool,
}

/// Counts since the start: 0 blocks made ahead (the maker's thread), 1 made
/// on the asking thread (none spare), 2 let go (wholly free), 3 buffers of
/// their own (too big for a block), 4 ranges given, 5 bytes in blocks now,
/// 6 bytes in ranges now, 7 bytes of their own buffers now, 8 blocks that
/// could not be made.
pub(super) struct Counts(pub(super) [AtomicU64; 9]);

struct Shared {
    kind: Kind,
    block_bytes: u64,
    device: ID3D12Device,
    state: Mutex<State>,
    wake: Condvar,
    counts: Counts,
}

// SAFETY: D3D12 objects are free-threaded; the mapped addresses are plain
// numbers, written through only by the holder of a range.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

/// Ranges of big buffers made ahead ([`Kind`]).
pub(super) struct Blocks(Arc<Shared>);

/// A range of a block, or a buffer of its own: given back (or let go) when
/// it goes.
pub(super) struct Placed {
    /// The block's buffer (or its own).
    pub(super) resource: ID3D12Resource,
    /// The card's address of the range.
    pub(super) gpu: u64,
    /// The CPU's address of the range (inputs), else null.
    pub(super) cpu: *mut u8,
    /// Its bytes.
    pub(super) bytes: u64,
    from: Option<(Arc<Shared>, u64, u64)>,
    #[cfg(feature = "diagnostics")]
    book: u64,
}

// SAFETY: as [`Shared`]; the CPU address is written only by its holder.
unsafe impl Send for Placed {}
// SAFETY: as above.
unsafe impl Sync for Placed {}

impl Placed {
    /// A buffer of its own, `resource`, whole.
    pub(super) fn own(resource: ID3D12Resource, bytes: u64) -> Self {
        // SAFETY: a live resource.
        let gpu = unsafe { resource.GetGPUVirtualAddress() };
        Placed {
            resource,
            gpu,
            cpu: std::ptr::null_mut(),
            bytes,
            from: None,
            #[cfg(feature = "diagnostics")]
            book: 0,
        }
    }
}

impl Drop for Placed {
    fn drop(&mut self) {
        #[cfg(feature = "diagnostics")]
        crate::book::range_gone(self.book);
        match self.from.take() {
            Some((shared, id, offset)) if id != OWN => shared.give(id, offset, self.bytes),
            // (A buffer of its own: its bytes counted out; it goes with
            // `resource`.)
            Some((shared, ..)) => {
                shared.counts.0[7].fetch_sub(self.bytes, Ordering::Relaxed);
            }
            None => {}
        }
    }
}

/// The block id of a buffer of its own ([`Placed::from`]).
const OWN: u64 = u64::MAX;

impl Shared {
    fn make(&self) -> Option<Made> {
        let (heap, flags, state) = match self.kind {
            Kind::Structures => (
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            ),
            Kind::Inputs => (D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ),
        };
        let resource = match buffer(&self.device, heap, self.block_bytes, flags, state) {
            Ok(r) => r,
            Err(e) => {
                self.counts.0[8].fetch_add(1, Ordering::Relaxed);
                tracing::warn!(error = %e, kind = self.kind.name(), "hardware RT: a block could not be made");
                return None;
            }
        };
        let mut cpu = 0usize;
        if self.kind == Kind::Inputs {
            let mut ptr = std::ptr::null_mut();
            // SAFETY: an upload buffer, mapped for its life.
            if unsafe { resource.Map(0, None, Some(&mut ptr)) }.is_err() || ptr.is_null() {
                self.counts.0[8].fetch_add(1, Ordering::Relaxed);
                return None;
            }
            cpu = ptr as usize;
        }
        let bytes = self.block_bytes;
        crate::host::name(&resource, || format!("hardware RT: block of {} ({bytes:#x} bytes)", self.kind.name()));
        // SAFETY: a live resource.
        let gpu = unsafe { resource.GetGPUVirtualAddress() };
        self.counts.0[5].fetch_add(bytes, Ordering::Relaxed);
        Some(Made { resource, gpu, cpu })
    }

    fn give(&self, id: u64, offset: u64, len: u64) {
        let gone = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(i) = s.blocks.iter().position(|b| b.id == id) else { return };
            let b = &mut s.blocks[i];
            b.free.give(offset, len);
            self.counts.0[6].fetch_sub(len, Ordering::Relaxed);
            // Wholly free: let go when another block is free or spare.
            let whole = b.free.is_whole(self.block_bytes);
            let others_free = !s.spare.is_empty()
                || s.blocks.iter().any(|o| o.id != id && o.free.is_whole(self.block_bytes));
            (whole && others_free).then(|| s.blocks.remove(i))
        };
        if let Some(b) = gone {
            self.counts.0[2].fetch_add(1, Ordering::Relaxed);
            self.counts.0[5].fetch_sub(self.block_bytes, Ordering::Relaxed);
            // (Every range of it was given back past the fences.)
            crate::host::retire_resource(b.made.resource);
        }
    }
}

impl Blocks {
    /// Blocks of `kind`, `block_bytes` each, with a thread that keeps one
    /// spare.
    pub(super) fn new(device: &ID3D12Device, kind: Kind, block_bytes: u64) -> Self {
        let shared = Arc::new(Shared {
            kind,
            block_bytes,
            device: device.clone(),
            state: Mutex::new(State { want: true, ..State::default() }),
            wake: Condvar::new(),
            counts: Counts([const { AtomicU64::new(0) }; 9]),
        });
        let maker = shared.clone();
        let spawned = std::thread::Builder::new().name(format!("victory-hwrt-{}", kind.name().replace(' ', "-"))).spawn(
            move || {
                loop {
                    {
                        let mut s = maker.state.lock().unwrap_or_else(|e| e.into_inner());
                        while !(s.want && s.spare.is_empty()) {
                            s = maker.wake.wait(s).unwrap_or_else(|e| e.into_inner());
                        }
                        s.want = false;
                    }
                    let made = maker.make();
                    let mut s = maker.state.lock().unwrap_or_else(|e| e.into_inner());
                    match made {
                        Some(m) => {
                            maker.counts.0[0].fetch_add(1, Ordering::Relaxed);
                            s.spare.push(m);
                        }
                        None => {
                            // (Asked again when a block is taken.)
                        }
                    }
                }
            },
        );
        if spawned.is_err() {
            tracing::warn!("hardware RT: no thread to make blocks ahead; they are made when needed");
        }
        Blocks(shared)
    }

    pub(super) fn counts(&self) -> &Counts {
        &self.0.counts
    }

    pub(super) fn block_bytes(&self) -> u64 {
        self.0.block_bytes
    }

    /// `bytes` (rounded up to [`ALIGN`]) for `what`: a range of a block, a
    /// block made here if none has room and none is spare (`made_here` told
    /// its time), or past a quarter of a block a buffer of its own
    /// (`own`, given the bytes, makes it).
    pub(super) fn take(
        &self,
        bytes: u64,
        what: impl FnOnce() -> String,
        own: impl FnOnce(u64) -> Option<ID3D12Resource>,
        made_here: impl FnOnce(std::time::Duration),
    ) -> Option<Placed> {
        let s = &self.0;
        let len = bytes.max(1).next_multiple_of(ALIGN);
        if len > s.block_bytes / 4 {
            let started = std::time::Instant::now();
            let resource = own(len)?;
            made_here(started.elapsed());
            s.counts.0[3].fetch_add(1, Ordering::Relaxed);
            s.counts.0[7].fetch_add(len, Ordering::Relaxed);
            crate::host::name(&resource, || format!("hardware RT: {} (a buffer of its own, {len:#x} bytes)", what()));
            let mut p = Placed::own(resource, len);
            p.from = Some((s.clone(), OWN, 0));
            if s.kind == Kind::Inputs {
                let mut ptr = std::ptr::null_mut();
                // SAFETY: an upload buffer of its own, mapped for its life
                // (unmapped with it).
                if unsafe { p.resource.Map(0, None, Some(&mut ptr)) }.is_err() || ptr.is_null() {
                    return None;
                }
                p.cpu = ptr.cast();
            }
            return Some(p);
        }
        let taken = self.cut(len);
        let (id, offset, gpu, cpu, resource) = match taken {
            Some(t) => t,
            None => {
                // None has room and none is spare: made here.
                let started = std::time::Instant::now();
                let made = s.make()?;
                made_here(started.elapsed());
                s.counts.0[1].fetch_add(1, Ordering::Relaxed);
                let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                st.spare.push(made);
                drop(st);
                self.cut(len)?
            }
        };
        s.counts.0[4].fetch_add(1, Ordering::Relaxed);
        s.counts.0[6].fetch_add(len, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        let book = crate::book::range(gpu, len, || format!("hardware RT: {} in block {id}", what()));
        #[cfg(not(feature = "diagnostics"))]
        let _ = what;
        Some(Placed {
            resource,
            gpu,
            cpu: if cpu == 0 { std::ptr::null_mut() } else { (cpu + offset as usize) as *mut u8 },
            bytes: len,
            from: Some((s.clone(), id, offset)),
            #[cfg(feature = "diagnostics")]
            book,
        })
    }

    /// `len` cut from the block with the smallest fitting range, a spare one
    /// taken into use if none fits: the block's id, the offset, the range's
    /// card and CPU (block start) addresses and the block's resource.
    fn cut(&self, len: u64) -> Option<(u64, u64, u64, usize, ID3D12Resource)> {
        let s = &self.0;
        let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        let best = st
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.free.best(len).map(|l| (l, i)))
            .min();
        let i = match best {
            Some((_, i)) => i,
            None => {
                let made = st.spare.pop()?;
                st.next_id += 1;
                let id = st.next_id;
                st.blocks.push(Block { id, made, free: Free::whole(s.block_bytes) });
                st.want = true;
                s.wake.notify_one();
                st.blocks.len() - 1
            }
        };
        let b = &mut st.blocks[i];
        let offset = b.free.take(len)?;
        Some((b.id, offset, b.made.gpu + offset, b.made.cpu, b.made.resource.clone()))
    }
}

/// A committed buffer of `bytes` in `heap`.
pub(super) fn buffer(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain committed buffer creation.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            },
            state,
            None,
            &mut res,
        )?;
    }
    res.ok_or_else(windows::core::Error::empty)
}

#[cfg(test)]
mod tests {
    use super::Free;

    #[test]
    fn ranges_are_cut_best_fit_and_joined_when_given_back() {
        let mut f = Free::whole(4096);
        let a = f.take(1024).unwrap();
        let b = f.take(1024).unwrap();
        let c = f.take(1024).unwrap();
        assert_eq!((a, b, c), (0, 1024, 2048));
        f.give(b, 1024);
        // Best fit: the 1024 hole, not the 1024 at the end... both are 1024:
        // the smaller offset of equal lengths.
        assert_eq!(f.take(512), Some(1024));
        f.give(1024, 512);
        f.give(a, 1024);
        assert_eq!(f.best(2048), Some(2048), "0..2048 joined");
        f.give(c, 1024);
        assert!(f.is_whole(4096), "all joined: {f:?}");
        assert_eq!(f.take(8192), None);
    }

    #[test]
    fn the_smallest_range_that_holds_is_taken() {
        let mut f = Free::whole(10_000);
        let x = f.take(1000).unwrap();
        let _y = f.take(500).unwrap();
        let z = f.take(3000).unwrap();
        let _w = f.take(100).unwrap();
        f.give(x, 1000);
        f.give(z, 3000);
        // Free: 0+1000, 1500+3000, 4600+5400: 900 fits best at 0.
        assert_eq!(f.take(900), Some(0));
        assert_eq!(f.take(2000), Some(1500));
    }
}
