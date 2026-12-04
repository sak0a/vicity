//! Keeps the card's clocks up between submissions (`VICTORY_CARD_AWAKE=1`; off
//! by default). The card stands idle half of every frame, some thirty times for
//! a millisecond or two each, while the CPU prepares the next submission. The
//! driver takes that for a light load and lowers the clocks, and what comes
//! next starts slow: a captured frame whose lists take 30 ms sent in one go
//! takes 38-40 ms with waits of 1.2-2.4 ms between its submissions
//! (`victory replay --pace`).
//!
//! One group of 64 threads counts on a compute queue, over and
//! over: it takes one or two of the card's few thousand wave slots, and the
//! card is never idle. Nothing is sent once no submission has gone out for
//! a quarter of a second (a title that stands still; not a menu, which goes on
//! drawing: the system's counter shows the compute queue at 100 % there too).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

/// About 2 ms at full clocks: 500 sends a second.
const COUNT: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer sum : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint x = id.x;
    [loop] for (uint i = 0; i < 400000u; i++) x = x * 1664525u + 1013904223u;
    sum.Store(id.x * 4u, x);
}
"#;

/// Quiet this long after the last submission.
const QUIET_MS: u64 = 250;

fn now_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// When a submission was last sent ([`now_ms`] plus one; 0: never).
static LAST: AtomicU64 = AtomicU64::new(0);

fn wanted() -> bool {
    let (last, now) = (LAST.load(Ordering::Relaxed), now_ms());
    last != 0 && now + 1 < last + QUIET_MS && (mode() != Mode::ByTurns || now / TURN_MS % 2 == 1)
}

/// With `VICTORY_CARD_AWAKE=turns`: this long on, this long off.
const TURN_MS: u64 = 20_000;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Off,
    On,
    /// On and off by turns, to compare the two in one run (the log says when).
    ByTurns,
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_CARD_AWAKE").as_deref() {
        Ok("1") => Mode::On,
        Ok("turns") => Mode::ByTurns,
        _ => Mode::Off,
    })
}

/// A submission of the title's goes to `device`'s drawing queue.
pub(super) fn sent(device: &ID3D12Device) {
    if mode() == Mode::Off && load_ms() == 0 {
        return;
    }
    let now = now_ms();
    let before = LAST.swap(now + 1, Ordering::Relaxed);
    if mode() == Mode::ByTurns && before.saturating_sub(1) / TURN_MS != now / TURN_MS {
        tracing::info!(on = now / TURN_MS % 2 == 1, "the card is kept awake, by turns");
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        // Runs as long as the process does. (With the load alone the counting
        // is never wanted.)
        std::mem::forget(start_with(device, || mode() != Mode::Off && wanted(), load_ms()));
    });
}

/// Diagnostics, a measurement (`VICTORY_COMPUTE_LOAD_MS=<n>`; off, 0): a load
/// of ours of about `n` ms of the card's time on the compute queue above,
/// sent every second frame of the title's, depending on nothing of the
/// frame's lists. Whether the card's working on a frame (the card spans
/// line, `VICTORY_CARD_SPANS=1`) rises by all of it or by less says whether
/// a second queue's work runs beside the title's (round 15, E4). Nothing of
/// the title's goes to that queue.
fn load_ms() -> u64 {
    #[cfg(feature = "diagnostics")]
    {
        static MS: OnceLock<u64> = OnceLock::new();
        *MS.get_or_init(|| {
            let ms = std::env::var("VICTORY_COMPUTE_LOAD_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0).min(50);
            if ms > 0 {
                tracing::info!(
                    "a compute load of ours on a compute queue, about {ms} ms of the card's time every second frame \
                     (VICTORY_COMPUTE_LOAD_MS; its own time on the card spans line)"
                );
            }
            ms
        })
    }
    #[cfg(not(feature = "diagnostics"))]
    0
}

/// The thread that keeps the card busy; it ends when this is dropped.
pub(crate) struct Awake {
    stop: std::sync::Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Keeps the card of `device` busy while `wanted`.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn start(device: &ID3D12Device, wanted: impl Fn() -> bool + Send + 'static) -> Option<Awake> {
    start_with(device, wanted, 0)
}

/// [`start`], with [`load_ms`]'s load of `load` ms (0: none) sent on the same
/// queue.
fn start_with(device: &ID3D12Device, wanted: impl Fn() -> bool + Send + 'static, load: u64) -> Option<Awake> {
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (device, ended) = (device.clone(), stop.clone());
    let thread = std::thread::Builder::new()
        .name("victory-card-awake".into())
        .spawn(move || {
            if let Err(e) = run(&device, &wanted, &ended, load) {
                tracing::warn!(error = %e, "the card is not kept awake (or the compute load not sent)");
            }
        })
        .ok()?;
    Some(Awake {
        stop,
        thread: Some(thread),
    })
}

fn run(device: &ID3D12Device, wanted: &dyn Fn() -> bool, stop: &AtomicBool, load_ms: u64) -> windows::core::Result<()> {
    let code = super::compile(COUNT, windows::core::s!("main"), windows::core::s!("cs_5_1"))?;
    // SAFETY: plain object creation; the code lives through the calls, the
    // root signature is inside it. Two closed lists, sent in turn, whose
    // objects live until what was sent last has run.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
        let pso: ID3D12PipelineState = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        })?;
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
            ..Default::default()
        })?;
        let mut sum: Option<ID3D12Resource> = None;
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 256,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut sum,
        )?;
        let sum = sum.ok_or_else(windows::core::Error::empty)?;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
        let mut lists = Vec::new();
        for _ in 0..2 {
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &allocator, &pso)?;
            list.SetComputeRootSignature(&root);
            list.SetComputeRootUnorderedAccessView(0, sum.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);
            list.Close()?;
            lists.push(Some(list.cast::<ID3D12CommandList>()?));
        }
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        // The compute load (`VICTORY_COMPUTE_LOAD_MS`), if asked for: none if
        // it cannot be made (said), the counting goes on.
        let mut load = if load_ms > 0 {
            Load::new(device, &queue, load_ms)
                .inspect_err(|e| tracing::warn!(error = %e, "no compute load (VICTORY_COMPUTE_LOAD_MS)"))
                .ok()
        } else {
            None
        };
        let mut value = 0u64;
        let mut result = Ok(());
        while !stop.load(Ordering::Relaxed) && result.is_ok() {
            if let Some(Err(e)) = load.as_mut().map(|l| l.tick(&queue)) {
                tracing::warn!(error = %e, "the compute load stops (VICTORY_COMPUTE_LOAD_MS)");
                if let Some(l) = &load {
                    l.wait();
                }
                load = None;
            }
            if !wanted() {
                // (A frame's turn for the load is seen within this.)
                std::thread::sleep(Duration::from_millis(if load.is_some() { 1 } else { 2 }));
                continue;
            }
            // Never more than two on the way.
            if value >= 2 && fence.GetCompletedValue() + 2 <= value {
                result = fence.SetEventOnCompletion(value - 1, event);
                if result.is_ok() {
                    WaitForSingleObject(event, 1000);
                    result = device.GetDeviceRemovedReason();
                }
                continue;
            }
            queue.ExecuteCommandLists(&lists[(value % 2) as usize..][..1]);
            value += 1;
            result = queue.Signal(&fence, value);
        }
        if result.is_ok() && fence.GetCompletedValue() < value && fence.SetEventOnCompletion(value, event).is_ok() {
            WaitForSingleObject(event, INFINITE);
        }
        if let Some(load) = &load {
            load.wait();
        }
        let _ = CloseHandle(event);
        result
    }
}

/// The compute load's work: each thread counts `rounds` times and stores
/// what it got in its texel of a scratch texture.
const LOAD: &str = r#"
#define RS "RootConstants(num32BitConstants=1, b0), DescriptorTable(UAV(u0))"
cbuffer Load : register(b0) { uint rounds; };
RWTexture2D<uint> scratch : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint x = scratch[id.xy] ^ (id.x * 73856093u) ^ (id.y * 19349663u);
    [loop] for (uint i = 0; i < rounds; i++) x = x * 1664525u + 1013904223u;
    scratch[id.xy] = x;
}
"#;

/// The scratch texture's side: 4,096 groups of 64 threads, every unit of the
/// card busy.
const LOAD_SIDE: u32 = 512;

/// Diagnostics since the start: loads sent, the card's own nanoseconds on
/// them (by their stamps), loads left out as the last had not run yet.
static LOAD_COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// For the card spans line: the load's own time per frame since the last
/// call; empty without the load.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(super) fn load_text(frames: f64) -> String {
    if load_ms() == 0 {
        return String::new();
    }
    static LAST: std::sync::Mutex<[u64; 3]> = std::sync::Mutex::new([0; 3]);
    let now: [u64; 3] = std::array::from_fn(|i| LOAD_COUNTS[i].load(Ordering::Relaxed));
    let d: [u64; 3] = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::array::from_fn(|i| now[i].saturating_sub(last[i]));
        *last = now;
        d
    };
    let frames = frames.max(1.0);
    format!(
        "; our compute load on a compute queue of its own (VICTORY_COMPUTE_LOAD_MS={}, not in the above): {:.2} sent a frame, \
         {:.2} ms of the card's own a frame ({:.2} ms each), {:.2} left out as the last had not run",
        load_ms(),
        d[0] as f64 / frames,
        d[1] as f64 / 1e6 / frames,
        if d[0] == 0 { 0.0 } else { d[1] as f64 / 1e6 / d[0] as f64 },
        d[2] as f64 / frames,
    )
}

/// The compute load ([`load_ms`]): one list, recorded once its rounds are
/// sized by its own stamps, sent again every second frame once the last one
/// has run; its stamps are read then.
struct Load {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    _scratch: ID3D12Resource,
    views: ID3D12DescriptorHeap,
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The two stamps' mapping.
    stamps: *const u64,
    ticks_per_ns: f64,
    fence: ID3D12Fence,
    value: u64,
    /// Whether the last one sent has not been seen to run yet.
    flying: bool,
    /// The title's frame last looked at.
    frame: u64,
}

impl Load {
    /// Makes the load and sizes it to about `ms` ms: rounds doubled until one
    /// takes a millisecond or more, then scaled (the card's clocks may be low
    /// when it is sized; the line says what each one took).
    fn new(device: &ID3D12Device, queue: &ID3D12CommandQueue, ms: u64) -> windows::core::Result<Load> {
        let code = super::compile(LOAD, windows::core::s!("main"), windows::core::s!("cs_5_1"))?;
        // SAFETY: plain object creation; the code lives through the calls,
        // the root signature is inside it; the list is recorded and run one
        // time after another, each waited for before the next (sizing).
        unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
            let pso: ID3D12PipelineState = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?;
            let mut scratch: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(LOAD_SIDE),
                    Height: LOAD_SIDE,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                None,
                &mut scratch,
            )?;
            let scratch = scratch.ok_or_else(windows::core::Error::empty)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            device.CreateUnorderedAccessView(&scratch, None::<&ID3D12Resource>, None, views.GetCPUDescriptorHandleForHeapStart());
            let mut heap: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 2,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let mut back: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_READBACK,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 16,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut back,
            )?;
            let back = back.ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data))?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &allocator, &pso)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let mut load = Load {
                root,
                pso,
                _scratch: scratch,
                views,
                heap,
                back,
                allocator,
                list,
                stamps: data.cast::<u64>(),
                ticks_per_ns: queue.GetTimestampFrequency()? as f64 / 1e9,
                fence,
                value: 0,
                flying: false,
                frame: crate::queue::title_presents(),
            };
            // Sizing: one at a time, waited for.
            let mut rounds = 1_000u32;
            let took_ns = loop {
                load.record(rounds)?;
                load.send(queue)?;
                load.wait();
                load.flying = false;
                let took = load.took_ns();
                if took >= 1e6 || rounds >= 1 << 26 {
                    break took;
                }
                rounds = rounds.saturating_mul(2);
            };
            let sized = ((f64::from(rounds) * ms as f64 * 1e6 / took_ns.max(1.0)) as u64).clamp(1, u64::from(u32::MAX)) as u32;
            tracing::info!(
                "the compute load (VICTORY_COMPUTE_LOAD_MS={ms}): {rounds} rounds over a {LOAD_SIDE}x{LOAD_SIDE} texture took \
                 {:.2} ms on the card; {sized} rounds for {ms} ms",
                took_ns / 1e6
            );
            load.record(sized)?;
            Ok(load)
        }
    }

    /// Records the list anew for `rounds` (the last one sent has run).
    fn record(&self, rounds: u32) -> windows::core::Result<()> {
        // SAFETY: nothing recorded with the allocator is running (each run
        // is waited for before the next recording); live objects.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, &self.pso)?;
            self.list.SetComputeRootSignature(&self.root);
            self.list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            self.list.SetComputeRoot32BitConstant(0, rounds, 0);
            self.list.SetComputeRootDescriptorTable(1, self.views.GetGPUDescriptorHandleForHeapStart());
            self.list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            self.list.Dispatch(LOAD_SIDE / 8, LOAD_SIDE / 8, 1);
            self.list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            self.list.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &self.back, 0);
            self.list.Close()
        }
    }

    /// Sends the list once, behind nothing.
    fn send(&mut self, queue: &ID3D12CommandQueue) -> windows::core::Result<()> {
        // SAFETY: a closed list whose last run has finished.
        unsafe {
            queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>()?)]);
            self.value += 1;
            queue.Signal(&self.fence, self.value)?;
        }
        self.flying = true;
        Ok(())
    }

    /// Waits for the last one sent (up to a second).
    fn wait(&self) {
        // SAFETY: a fence of ours; no event: returns once it is there.
        unsafe {
            if self.fence.GetCompletedValue() < self.value {
                let _ = self.fence.SetEventOnCompletion(self.value, windows::Win32::Foundation::HANDLE::default());
            }
        }
    }

    /// What the last one that ran took on the card, by its stamps.
    fn took_ns(&self) -> f64 {
        // SAFETY: the read-back's mapping, two stamps, written by the card
        // before the fence the caller saw.
        let (start, end) = unsafe { (self.stamps.read_volatile(), self.stamps.add(1).read_volatile()) };
        end.saturating_sub(start) as f64 / self.ticks_per_ns.max(1e-9)
    }

    /// Once a millisecond or two: the last one's stamps once it ran; on a new
    /// frame of the title's, every second one, the next one if the last ran
    /// (else left out, counted).
    fn tick(&mut self, queue: &ID3D12CommandQueue) -> windows::core::Result<()> {
        // SAFETY: a fence of ours.
        if self.flying && unsafe { self.fence.GetCompletedValue() } >= self.value {
            self.flying = false;
            LOAD_COUNTS[1].fetch_add(self.took_ns() as u64, Ordering::Relaxed);
        }
        let frame = crate::queue::title_presents();
        if frame == self.frame {
            return Ok(());
        }
        self.frame = frame;
        if frame % 2 != 0 {
            return Ok(());
        }
        if self.flying {
            LOAD_COUNTS[2].fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        self.send(queue)?;
        LOAD_COUNTS[0].fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The compute load sized for 2 ms takes about that on the card, by its
    /// own stamps (bounds wide: the clocks and other tests' work vary it).
    #[test]
    fn the_compute_load_is_sized_by_its_own_stamps() {
        let Some(host) = crate::host::host() else {
            return;
        };
        // SAFETY: plain creation.
        let queue: ID3D12CommandQueue = unsafe {
            host.device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    ..Default::default()
                })
                .unwrap()
        };
        let mut load = Load::new(&host.device, &queue, 2).unwrap();
        for _ in 0..3 {
            load.send(&queue).unwrap();
            load.wait();
        }
        let took = load.took_ns() / 1e6;
        assert!(took > 0.2 && took < 20.0, "{took:.2} ms");
    }

    /// Card memory the CPU maps holds what the CPU wrote, with the card kept
    /// awake meanwhile; the thread ends when it is let go.
    #[test]
    fn mapped_card_memory_is_written_by_the_cpu_and_read_by_the_card() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let awake = start(&host.device, || true);
        assert!(awake.is_some());
        let Some((buffer, data)) = host.mapped_card_buffer(4096, true) else {
            return;
        };
        let (seen, back) = host.shared_buffer(4096).unwrap();
        // SAFETY: mappings of 4096 bytes; a list, a queue and a fence of the
        // test's own, and nothing is read before the copy has run.
        let read = unsafe {
            for i in 0..4096 {
                data.add(i).write((i * 7 + i / 251) as u8);
            }
            let device = &host.device;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            list.CopyBufferRegion(&seen, 0, &buffer, 0, 4096);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            // No event: returns when the fence is there.
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
            std::slice::from_raw_parts(back, 4096).to_vec()
        };
        assert!(read.iter().enumerate().all(|(i, &b)| b == (i * 7 + i / 251) as u8));
        drop(awake);
    }
}
