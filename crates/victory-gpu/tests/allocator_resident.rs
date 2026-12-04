//! Whether a command allocator nothing was recorded into is resident memory
//! of the PC or only commit: the process's working set and private bytes,
//! the PC's available memory and commit, and the card's memory counters for
//! the process (DXGI's local and non-local use, and the "GPU Process Memory"
//! counters), before and after making 1,000 allocators, after a small list
//! recorded on each, after the working set is emptied (memory the system can
//! page out leaves it then, memory the driver holds in place does not), and
//! after they go. A table, no check.
//!
//! Run by hand on the PC whose driver is in question (it needs a card):
//! `cargo test -p victory-gpu --test allocator_resident -- --ignored --nocapture`
//! The adapter is the one whose name holds `VICTORY_TEST_ADAPTER` if set,
//! else the one with the most memory of its own (not the processor's
//! graphics, which may be the default adapter).
//!
//! `pooled_lists_resident` (also ignored) compares host lists with an
//! allocator each against the same lists recording through the pool of
//! `VICTORY_ALLOCATOR_POOL` (its bookkeeping, `src/host/allocators/book.rs`,
//! driven here with real allocators), with and without several recordings
//! on one allocator. Run it on its own (the two tests read the same
//! process's memory):
//! `cargo test -p victory-gpu --test allocator_resident pooled -- --ignored --nocapture`
//! With `VICTORY_TEST_D3D_DEBUG` set the debug layer is on and any error it
//! reports (an allocator reset while a list of it runs) fails the test.
#![cfg(windows)]

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// One reading, in bytes.
#[derive(Clone, Copy, Default)]
struct Reading {
    working_set: u64,
    private: u64,
    available: u64,
    commit: u64,
    local: u64,
    non_local: u64,
    pdh_dedicated: u64,
    pdh_shared: u64,
    pdh_committed: u64,
}

const COLUMNS: [&str; 9] = [
    "working set",
    "private",
    "PC available",
    "PC commit",
    "DXGI local",
    "DXGI non-local",
    "GPU dedicated",
    "GPU shared",
    "GPU committed",
];

impl Reading {
    fn values(&self) -> [u64; 9] {
        [
            self.working_set,
            self.private,
            self.available,
            self.commit,
            self.local,
            self.non_local,
            self.pdh_dedicated,
            self.pdh_shared,
            self.pdh_committed,
        ]
    }
}

/// The "GPU Process Memory" counters of this process, summed over its
/// instances (one per adapter and segment kind).
struct Pdh {
    query: windows_sys::Win32::System::Performance::PDH_HQUERY,
    counters: [windows_sys::Win32::System::Performance::PDH_HCOUNTER; 3],
}

impl Pdh {
    fn open() -> Option<Pdh> {
        use windows_sys::Win32::System::Performance::{PdhAddEnglishCounterW, PdhCloseQuery, PdhOpenQueryW};
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let paths = [
            wide("\\GPU Process Memory(*)\\Dedicated Usage"),
            wide("\\GPU Process Memory(*)\\Shared Usage"),
            wide("\\GPU Process Memory(*)\\Total Committed"),
        ];
        // SAFETY: a query of our own and counters added to it, with paths
        // that live across the calls; closed again if a counter fails.
        unsafe {
            let mut query = std::ptr::null_mut();
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            let mut counters = [std::ptr::null_mut(); 3];
            for (path, counter) in paths.iter().zip(&mut counters) {
                if PdhAddEnglishCounterW(query, path.as_ptr(), 0, counter) != 0 {
                    PdhCloseQuery(query);
                    return None;
                }
            }
            Some(Pdh { query, counters })
        }
    }

    /// Dedicated, shared and total committed bytes of this process.
    fn sample(&self) -> Option<[u64; 3]> {
        use windows_sys::Win32::System::Performance::PdhCollectQueryData;
        // SAFETY: our own open query.
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let ours = format!("pid_{}_", std::process::id());
        let mut out = [0u64; 3];
        for (counter, sum) in self.counters.iter().zip(&mut out) {
            *sum = read_array(*counter)?.iter().filter(|(name, _)| name.starts_with(&ours)).map(|(_, v)| v).sum();
        }
        Some(out)
    }
}

impl Drop for Pdh {
    fn drop(&mut self) {
        // SAFETY: our own open query, closed once.
        unsafe {
            windows_sys::Win32::System::Performance::PdhCloseQuery(self.query);
        }
    }
}

/// Every instance of a wildcard counter after a collection, as bytes (as
/// `crate::others` reads them).
fn read_array(counter: windows_sys::Win32::System::Performance::PDH_HCOUNTER) -> Option<Vec<(String, u64)>> {
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_MORE_DATA, PdhGetFormattedCounterArrayW,
    };
    let (mut size, mut count) = (0u32, 0u32);
    // SAFETY: asking the size first, with no buffer.
    let first = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, std::ptr::null_mut()) };
    if first != PDH_MORE_DATA || size == 0 {
        return (first == 0).then(Vec::new);
    }
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    // SAFETY: a buffer of at least `size` bytes, aligned for the items.
    if unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, items) } != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        // SAFETY: `count` items were written at the buffer's start.
        let item = unsafe { &*items.add(i) };
        if item.FmtValue.CStatus > 1 || item.szName.is_null() {
            continue;
        }
        // SAFETY: a NUL-terminated name inside the buffer.
        let name = unsafe {
            let mut len = 0;
            while *item.szName.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len))
        };
        // SAFETY: asked for as a 64-bit value.
        let value = unsafe { item.FmtValue.Anonymous.largeValue };
        out.push((name, value.max(0) as u64));
    }
    Some(out)
}

fn read(adapter: &IDXGIAdapter3, pdh: Option<&Pdh>) -> Reading {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    let (mut local, mut non_local) = (DXGI_QUERY_VIDEO_MEMORY_INFO::default(), DXGI_QUERY_VIDEO_MEMORY_INFO::default());
    // SAFETY: plain queries.
    unsafe {
        let _ = adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut local);
        let _ = adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut non_local);
    }
    let [pdh_dedicated, pdh_shared, pdh_committed] = pdh.and_then(Pdh::sample).unwrap_or_default();
    Reading {
        working_set: c.WorkingSetSize as u64,
        private: c.PagefileUsage as u64,
        available: m.ullAvailPhys,
        commit: m.ullTotalPageFile - m.ullAvailPageFile,
        local: local.CurrentUsage,
        non_local: non_local.CurrentUsage,
        pdh_dedicated,
        pdh_shared,
        pdh_committed,
    }
}

/// Empties the process's working set: what can be paged leaves it.
fn empty_working_set() {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: our own process.
    unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
}

/// The adapter asked for by name (`VICTORY_TEST_ADAPTER`), else the
/// hardware one with the most memory of its own.
fn adapter() -> Option<(IDXGIAdapter1, String)> {
    let wanted = std::env::var("VICTORY_TEST_ADAPTER").ok().map(|s| s.to_lowercase());
    // SAFETY: plain factory calls.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let mut best: Option<(IDXGIAdapter1, String, usize)> = None;
        for i in 0.. {
            let Ok(a) = factory.EnumAdapters1(i) else {
                break;
            };
            let Ok(d) = a.GetDesc1() else {
                continue;
            };
            if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
            let name = String::from_utf16_lossy(&d.Description[..len]);
            if let Some(wanted) = &wanted {
                if name.to_lowercase().contains(wanted.as_str()) {
                    return Some((a, name));
                }
                continue;
            }
            if best.as_ref().is_none_or(|b| d.DedicatedVideoMemory > b.2) {
                best = Some((a, name, d.DedicatedVideoMemory));
            }
        }
        best.map(|(a, name, _)| (a, name))
    }
}

/// Records `commands` cheap commands (root constants and UAV barriers on
/// no resource), as `allocator_memory` does.
///
/// # Safety
/// `list` is open.
unsafe fn record(list: &ID3D12GraphicsCommandList, commands: u32) {
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    };
    for i in 0..commands {
        // SAFETY: an open list; a barrier on no resource is valid.
        unsafe {
            if i % 2 == 0 {
                list.ResourceBarrier(std::slice::from_ref(&barrier));
            } else {
                list.OMSetStencilRef(i);
            }
        }
    }
}

#[test]
#[ignore = "a measurement for the PC it runs on; needs a card"]
fn untouched_allocators_resident_or_commit() {
    let Some((adapter, name)) = adapter() else {
        eprintln!("no adapter: skipped");
        return;
    };
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: plain creation on that adapter.
    if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
        eprintln!("no device on {name}: skipped");
        return;
    }
    let Some(device) = device else {
        return;
    };
    let Ok(adapter3) = adapter.cast::<IDXGIAdapter3>() else {
        eprintln!("no IDXGIAdapter3 on {name}: skipped");
        return;
    };
    let pdh = Pdh::open();
    eprintln!(
        "adapter: {name}; GPU Process Memory counters: {}",
        if pdh.is_some() { "read" } else { "not to be had (columns 0)" }
    );
    const N: usize = 1000;
    let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
    let settle = || std::thread::sleep(std::time::Duration::from_millis(500));
    let mut rows: Vec<(&str, Reading)> = Vec::new();
    settle();
    rows.push(("start (device made)", read(&adapter3, pdh.as_ref())));
    empty_working_set();
    settle();
    rows.push(("start, working set emptied", read(&adapter3, pdh.as_ref())));
    // SAFETY: plain object creation and recording on lists this test owns;
    // nothing is ever submitted.
    unsafe {
        let allocators: Vec<ID3D12CommandAllocator> = (0..N).map(|_| device.CreateCommandAllocator(kind).unwrap()).collect();
        settle();
        rows.push(("1,000 allocators made, nothing recorded", read(&adapter3, pdh.as_ref())));
        empty_working_set();
        settle();
        rows.push(("  and the working set emptied", read(&adapter3, pdh.as_ref())));
        let lists: Vec<ID3D12GraphicsCommandList> = allocators
            .iter()
            .map(|allocator| {
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, allocator, None).unwrap();
                record(&list, 64);
                list.Close().unwrap();
                list
            })
            .collect();
        settle();
        rows.push(("a list of 64 commands recorded on each, closed", read(&adapter3, pdh.as_ref())));
        std::thread::sleep(std::time::Duration::from_secs(2));
        rows.push(("  2 s later", read(&adapter3, pdh.as_ref())));
        empty_working_set();
        settle();
        rows.push(("  and the working set emptied", read(&adapter3, pdh.as_ref())));
        for (allocator, list) in allocators.iter().zip(&lists) {
            allocator.Reset().unwrap();
            list.Reset(allocator, None).unwrap();
            list.Close().unwrap();
        }
        settle();
        rows.push(("each allocator reset, its list closed empty", read(&adapter3, pdh.as_ref())));
        drop(lists);
        drop(allocators);
        settle();
        rows.push(("all let go", read(&adapter3, pdh.as_ref())));
    }
    // The table: each value in MB, and its change from the row above.
    let mb = |v: i64| v as f64 / (1 << 20) as f64;
    let mut header = format!("{:<48}", "step (MB; change from the row above)");
    for c in COLUMNS {
        header.push_str(&format!(" | {c:>22}"));
    }
    eprintln!("{header}");
    let mut before: Option<Reading> = None;
    for (what, r) in &rows {
        let mut line = format!("{what:<48}");
        for (i, v) in r.values().iter().enumerate() {
            let change = before.map_or(0, |b| *v as i64 - b.values()[i] as i64);
            line.push_str(&format!(" | {:>10.1} ({:>+9.1})", mb(*v as i64), mb(change)));
        }
        eprintln!("{line}");
        before = Some(*r);
    }
    let per = |a: usize, b: usize, i: usize| (rows[b].1.values()[i] as f64 - rows[a].1.values()[i] as f64) / 1024.0 / N as f64;
    eprintln!(
        "each untouched allocator: working set {:+.1} KB, private {:+.1} KB, PC commit {:+.1} KB, DXGI non-local {:+.1} KB, \
         GPU shared {:+.1} KB, GPU committed {:+.1} KB; after the working set was emptied, working set {:+.1} KB against the \
         emptied start",
        per(1, 2, 0),
        per(1, 2, 1),
        per(1, 2, 3),
        per(1, 2, 5),
        per(1, 2, 7),
        per(1, 2, 8),
        per(1, 3, 0),
    );
    eprintln!(
        "each with a small list: working set {:+.1} KB, private {:+.1} KB, DXGI non-local {:+.1} KB, GPU shared {:+.1} KB \
         (against the untouched allocators, emptied); after the working set was emptied again {:+.1} KB",
        per(3, 4, 0),
        per(3, 4, 1),
        per(3, 4, 5),
        per(3, 4, 7),
        per(3, 6, 0),
    );
}

/// The pool's bookkeeping, as `VICTORY_ALLOCATOR_POOL` uses it.
#[allow(dead_code)]
#[path = "../src/host/allocators/book.rs"]
mod book;

/// Records each of `lists` once (64 commands, closed), `per` lists a
/// submission, each on a lease of `book` with `pack` recordings at most on
/// an allocator between resets. A submission's leases go back `depth`
/// submissions later, as the host lists' go back at their landing, without
/// looking at the fence: the book resets an allocator only once the fence
/// has passed its lists' newest submission. Waits for all at the end and
/// gives every lease back.
///
/// # Safety
/// `lists` are closed lists of `device`, on no allocator or one that ran.
#[allow(clippy::too_many_arguments)]
unsafe fn through_pool(
    device: &ID3D12Device,
    queue: &ID3D12CommandQueue,
    fence: &ID3D12Fence,
    value: &mut u64,
    lists: &[ID3D12GraphicsCommandList],
    pack: u32,
    per: usize,
    depth: usize,
    book: &mut book::Book<ID3D12CommandAllocator>,
) {
    let mut pending: std::collections::VecDeque<(u64, Vec<book::Lease<ID3D12CommandAllocator>>)> = Default::default();
    for chunk in lists.chunks(per) {
        // SAFETY: the caller's; each lease is this loop's alone, reset only
        // when the book says its lists have run; every list recorded on it
        // was closed before its lease went back.
        unsafe {
            let finished = fence.GetCompletedValue();
            let mut leases = Vec::with_capacity(chunk.len());
            for list in chunk {
                let mut lease = match book.take(finished, pack) {
                    book::Taken::Continue(lease) => lease,
                    book::Taken::Reset(lease) => {
                        lease.allocator.Reset().unwrap();
                        lease
                    }
                    book::Taken::Make(id) => {
                        book.made(id, device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap())
                    }
                };
                list.Reset(&lease.allocator, None).unwrap();
                record(list, 64);
                list.Close().unwrap();
                book.closed(&mut lease, pack);
                leases.push(lease);
            }
            let run: Vec<Option<ID3D12CommandList>> = chunk.iter().map(|l| l.cast().ok()).collect();
            queue.ExecuteCommandLists(&run);
            *value += 1;
            queue.Signal(fence, *value).unwrap();
            pending.push_back((*value, leases));
            while pending.len() > depth {
                if let Some((after, leases)) = pending.pop_front() {
                    for lease in leases {
                        let _ = book.give(lease, after, 0);
                    }
                }
            }
        }
    }
    for (after, leases) in pending {
        for lease in leases {
            let _ = book.give(lease, after, 0);
        }
    }
    // SAFETY: our fence; a null event waits until it is reached.
    unsafe { fence.SetEventOnCompletion(*value, windows::Win32::Foundation::HANDLE::default()).unwrap() };
}

#[test]
#[ignore = "a measurement for the PC it runs on; needs a card"]
fn pooled_lists_resident() {
    let Some((adapter, name)) = adapter() else {
        eprintln!("no adapter: skipped");
        return;
    };
    let debug = std::env::var_os("VICTORY_TEST_D3D_DEBUG").is_some();
    if debug {
        let mut layer: Option<ID3D12Debug> = None;
        // SAFETY: plain calls, before the device is made.
        unsafe {
            if D3D12GetDebugInterface(&mut layer).is_ok()
                && let Some(layer) = layer
            {
                layer.EnableDebugLayer();
            }
        }
    }
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: plain creation on that adapter.
    if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
        eprintln!("no device on {name}: skipped");
        return;
    }
    let Some(device) = device else {
        return;
    };
    let Ok(adapter3) = adapter.cast::<IDXGIAdapter3>() else {
        eprintln!("no IDXGIAdapter3 on {name}: skipped");
        return;
    };
    let Ok(device4) = device.cast::<ID3D12Device4>() else {
        eprintln!("no ID3D12Device4 on {name}: skipped");
        return;
    };
    let pdh = Pdh::open();
    // 1,000 lists, 12 a submission (the title's 208 a frame in 17.8
    // submissions), leases back 20 submissions later (240 lists in the air).
    const N: usize = 1000;
    const PER: usize = 12;
    const DEPTH: usize = 20;
    eprintln!(
        "adapter: {name}; debug layer {}; GPU Process Memory counters: {}; {N} lists of 64 commands, {PER} a submission, \
         leases back {DEPTH} submissions later",
        if debug { "on" } else { "off" },
        if pdh.is_some() { "read" } else { "not to be had (columns 0)" }
    );
    let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
    let settle = || std::thread::sleep(std::time::Duration::from_millis(500));
    let mut rows: Vec<(String, Reading)> = Vec::new();
    // Per case: its name, allocators made, idle at the end, and its rows
    // "lists alive and run" and "working set emptied".
    let mut cases: Vec<(String, u64, u64, usize, usize)> = Vec::new();
    let mut value = 0u64;
    // SAFETY: plain object creation, recording and submission on objects
    // this test owns; everything sent is waited for before it is let go.
    unsafe {
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() }).unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        empty_working_set();
        settle();
        rows.push(("start (device made), working set emptied".into(), read(&adapter3, pdh.as_ref())));
        // Today: an allocator each.
        {
            let allocators: Vec<ID3D12CommandAllocator> = (0..N).map(|_| device.CreateCommandAllocator(kind).unwrap()).collect();
            let lists: Vec<ID3D12GraphicsCommandList> = allocators
                .iter()
                .map(|allocator| {
                    let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, allocator, None).unwrap();
                    record(&list, 64);
                    list.Close().unwrap();
                    list
                })
                .collect();
            for chunk in lists.chunks(PER) {
                let run: Vec<Option<ID3D12CommandList>> = chunk.iter().map(|l| l.cast().ok()).collect();
                queue.ExecuteCommandLists(&run);
            }
            value += 1;
            queue.Signal(&fence, value).unwrap();
            fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default()).unwrap();
            settle();
            rows.push((format!("own: {N} lists, an allocator each, ran"), read(&adapter3, pdh.as_ref())));
            empty_working_set();
            settle();
            rows.push(("  and the working set emptied".into(), read(&adapter3, pdh.as_ref())));
            cases.push(("own".into(), N as u64, 0, rows.len() - 2, rows.len() - 1));
            drop(lists);
            drop(allocators);
            empty_working_set();
            settle();
            rows.push(("  all let go, working set emptied".into(), read(&adapter3, pdh.as_ref())));
        }
        for pack in [1u32, 16] {
            let lists: Vec<ID3D12GraphicsCommandList> = (0..N)
                .map(|_| device4.CreateCommandList1(0, kind, D3D12_COMMAND_LIST_FLAG_NONE).unwrap())
                .collect();
            let mut book = book::Book::new();
            through_pool(&device, &queue, &fence, &mut value, &lists, pack, PER, DEPTH, &mut book);
            let (waiting, ready) = book.idle();
            settle();
            rows.push((
                format!("pool, pack {pack}: {N} lists ran, {} allocators made", book.counts.made),
                read(&adapter3, pdh.as_ref()),
            ));
            empty_working_set();
            settle();
            rows.push(("  and the working set emptied".into(), read(&adapter3, pdh.as_ref())));
            cases.push((format!("pool, pack {pack}"), book.counts.made, (waiting + ready) as u64, rows.len() - 2, rows.len() - 1));
            // The spare ones go (`VICTORY_ALLOCATOR_SPARE`): all of them here.
            let gone = book.trim(fence.GetCompletedValue(), u64::MAX, 0, 0, false);
            let let_go = gone.len();
            drop(gone);
            drop(book);
            empty_working_set();
            settle();
            rows.push((format!("  its {let_go} allocators let go, the lists kept"), read(&adapter3, pdh.as_ref())));
            drop(lists);
            empty_working_set();
            settle();
            rows.push(("  the lists let go too".into(), read(&adapter3, pdh.as_ref())));
        }
        // The debug layer's errors, if it is on.
        if let Ok(info) = device.cast::<ID3D12InfoQueue>() {
            let mut errors = Vec::new();
            for i in 0..info.GetNumStoredMessages() {
                let mut len = 0usize;
                let _ = info.GetMessage(i, None, &mut len);
                let mut bytes = vec![0u64; len.div_ceil(8)];
                let message = bytes.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if info.GetMessage(i, Some(message), &mut len).is_ok()
                    && matches!((*message).Severity, D3D12_MESSAGE_SEVERITY_ERROR | D3D12_MESSAGE_SEVERITY_CORRUPTION)
                {
                    let text = std::ffi::CStr::from_ptr((*message).pDescription.cast());
                    errors.push(text.to_string_lossy().into_owned());
                }
            }
            eprintln!("debug layer on: {} errors", errors.len());
            assert!(errors.is_empty(), "{errors:?}");
        }
    }
    let mb = |v: i64| v as f64 / (1 << 20) as f64;
    let mut header = format!("{:<56}", "step (MB; change from the row above)");
    for c in COLUMNS {
        header.push_str(&format!(" | {c:>22}"));
    }
    eprintln!("{header}");
    let mut before: Option<Reading> = None;
    for (what, r) in &rows {
        let mut line = format!("{what:<56}");
        for (i, v) in r.values().iter().enumerate() {
            let change = before.map_or(0, |b| *v as i64 - b.values()[i] as i64);
            line.push_str(&format!(" | {:>10.1} ({:>+9.1})", mb(*v as i64), mb(change)));
        }
        eprintln!("{line}");
        before = Some(*r);
    }
    // Per list, against the emptied start (row 0).
    let per = |row: usize, column: usize| (rows[row].1.values()[column] as f64 - rows[0].1.values()[column] as f64) / 1024.0 / N as f64;
    for (what, allocators, idle, ran, emptied) in &cases {
        eprintln!(
            "{what}: {allocators} allocators made ({idle} idle in the pool at the end); per list, the lists alive and run: \
             working set {:+.1} KB, private {:+.1} KB, GPU shared {:+.1} KB, GPU committed {:+.1} KB; after the working set \
             was emptied: working set {:+.1} KB, GPU shared {:+.1} KB",
            per(*ran, 0),
            per(*ran, 1),
            per(*ran, 7),
            per(*ran, 8),
            per(*emptied, 0),
            per(*emptied, 7),
        );
    }
}
