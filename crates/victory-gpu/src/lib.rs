//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

#[cfg(windows)]
mod ambient;
#[cfg(windows)]
mod lightprobe;
#[cfg(windows)]
mod texlate;
#[cfg(windows)]
mod texstore;
#[cfg(all(windows, feature = "diagnostics"))]
mod late;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod compose;
pub mod console;
#[cfg(windows)]
mod bigalloc;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
#[cfg(all(windows, feature = "diagnostics"))]
mod flash;
#[cfg(all(windows, feature = "diagnostics"))]
mod flashrec;
#[cfg(windows)]
mod bake;
#[cfg(windows)]
pub mod bvh_calls;
#[cfg(windows)]
pub mod bvh_sizes;
#[cfg(windows)]
mod cores;
/// Why table entries take the slow path, and what binding costs
/// (`VICTORY_BIND_CENSUS=1`; off by default).
#[cfg(windows)]
mod census;
#[cfg(windows)]
mod cardall;
/// Buffer classes from the title's creation call (`VICTORY_CARD_CLASS`; off
/// by default): its census, its audit, card-owned buffers left on the card.
#[cfg(windows)]
pub mod cardclass;
#[cfg(windows)]
mod cardowns;
#[cfg(windows)]
mod landreads;
#[cfg(windows)]
mod pace;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
pub mod dxgi;
#[cfg(windows)]
pub mod external;
pub mod fence;
pub mod frame;
/// When the title is told a frame is done (`VICTORY_FRAME_END_FENCE`; landed by default).
#[cfg(windows)]
mod frame_end;
#[cfg(windows)]
pub mod framegen;
/// Streamed geometry's windows on the card (`VICTORY_GEOMETRY_ON_CARD=1`).
#[cfg(windows)]
mod geomcard;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
mod host;
/// Hardware ray tracing (`VICTORY_HW_RT=1`, off by default): DXR 1.1
/// structures for the title's `XboxBvhBuilder` calls (from mandy).
#[cfg(windows)]
pub mod hwrt;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod port;
#[cfg(windows)]
mod port_cbv;
#[cfg(windows)]
pub mod port_descriptors;
#[cfg(windows)]
mod port_journal;
#[cfg(windows)]
mod land;
#[cfg(windows)]
mod ledger;
pub mod list;
mod live;
pub mod object;
#[cfg(windows)]
pub mod overlay;
pub mod pipeline;
#[cfg(windows)]
mod picked;
#[cfg(windows)]
mod pool;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod residency;
#[cfg(windows)]
mod commit;
pub mod resource;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
/// Disk outcome for one translated shader.
#[derive(Debug, PartialEq, Eq)]
pub enum ShaderPublication {
    Hit,
    Stored,
    Unstored(String),
}

#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
mod soft;
/// What the screen shows: refreshes per shown picture (`VICTORY_SHOWN_INTERVALS=1`; off by default).
#[cfg(windows)]
mod shown;
/// DirectStorage's reads as they complete: the long-frame line's count of
/// bytes taken again that a read put there before, and `VICTORY_COPY_AHEAD`.
#[cfg(windows)]
mod streamed;
/// Refreshes against what DirectStorage and the mapper tell of
/// (`VICTORY_SYNC_TELL_COUNT`, `VICTORY_SYNC_TELL`; off by default).
#[cfg(windows)]
mod synctell;
#[cfg(windows)]
mod tiles;
pub mod signature;
/// The lane's stages frame by frame, long frames apart (`VICTORY_SUBMIT_STAGES`).
mod stages;
mod switch;
#[cfg(all(windows, feature = "diagnostics"))]
mod ab;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texture;
pub mod timeline;
#[cfg(windows)]
pub mod titlewrite;
/// Windows of title memory over memory the title no longer maps: their census
/// and `VICTORY_WINDOWS_UNMAPPED_GO` (off by default).
#[cfg(windows)]
mod unmapped;
#[cfg(windows)]
mod upload;
#[cfg(windows)]
mod vram;
#[cfg(windows)]
mod others;
#[cfg(windows)]
mod watch;
#[cfg(all(windows, feature = "diagnostics"))]
mod watchdraw;
#[cfg(windows)]
mod texback;
/// AMD Anti-Lag 2 at the title's game tick (`VICTORY_ANTILAG2=1`; off by
/// default, nothing hooked without it or the tick meter).
#[cfg(windows)]
pub mod antilag;
/// Time from the title's game tick to our Present of its frame
/// (`VICTORY_TICK_METER=1`, and with Anti-Lag 2; off by default).
#[cfg(windows)]
mod tick_meter;

#[cfg(windows)]
pub use cores::{title_named_processors, title_names_processors};
#[cfg(windows)]
pub use host::on_failure;

/// Whether `switch` is on now, if it is one of those `VICTORY_AB` turns on and
/// off while the title runs (`ab`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn switched(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// The title's main image is mapped at `base`: reads of landed bytes from
/// its code are the title's (`VICTORY_LAND_READS`, `VICTORY_CARD_OWNS`).
#[cfg(windows)]
pub fn note_title_image(base: usize) {
    if base != 0 {
        landreads::title_image(base);
    }
}

/// The running title's own folder of ours (`<data>\<title id>`): the kept
/// list of `crate::cardall` (`VICTORY_CARD_OWNS_ALL`) is read from it and
/// written to it.
#[cfg(windows)]
pub fn note_title_data(dir: &std::path::Path) {
    cardall::title_data(dir);
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}

/// Without the diagnostics the frame's phase is not followed (it is
/// counted by `copystat`, at every list call and submission): the sampling
/// profiler of the release build says 0 for every sample.
#[cfg(all(windows, not(feature = "diagnostics")))]
pub fn frame_phase() -> u32 {
    0
}

/// For the sampling profiler: the title's thread that last submitted to a
/// queue of ours, and the one that last presented (0: none yet).
#[cfg(windows)]
pub fn title_threads() -> [u32; 2] {
    queue::title_threads()
}

/// `VICTORY_BORDERLESS=1`: the title's window covers a monitor of the
/// adapter that renders without a frame, exactly at the monitor's size
/// ([`borderless_screen`], `victory_hle::modules::lifecycle`), and the
/// picture is shown at its own size in the middle of it, black around it,
/// where it fits (3840x2160 on a 5120x2160 screen: 640 black columns each
/// side; 2560x1440 on a 2560x1440 screen: pixel for pixel); where it does
/// not, it is scaled to the window as without the switch.
pub fn borderless() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch::on("VICTORY_BORDERLESS"))
}

/// Which screen a borderless window covers ([`borderless`]).
#[cfg(windows)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BorderlessScreen {
    /// A monitor of the adapter that renders (its primary one where it owns
    /// the desktop's primary output): its desktop rectangle, left, top,
    /// right, bottom, in the screen's pixels.
    Output { device_name: String, desktop: [i32; 4], adapter: String, how: String },
    /// The adapter that renders has no monitor on the desktop: no borderless
    /// window (one on another adapter's monitor would be shown across
    /// adapters).
    NoOutput { adapter: String, how: String },
    /// Which adapter renders, or its monitors, are not known: no borderless
    /// window either (the window keeps its frame where the title puts it,
    /// and the presenter's "presenting across adapters" checks say where).
    Unknown { why: String },
}

/// The screen a borderless window covers: a monitor of the adapter the host
/// device is made on, or, before it is made, of the one it will be made on
/// (`VICTORY_D3D12_ADAPTER`, else DXGI's high-performance order). Asked
/// again each time (DXGI queries only, no device is made).
#[cfg(windows)]
pub fn borderless_screen() -> BorderlessScreen {
    host::borderless_screen()
}

/// Frames the title has begun (its frame waits that ended), for logs.
pub fn frames_begun() -> u64 {
    frame::current()
}

/// When the frames stop (the hang watch, after its dump): the host's fences,
/// what is in the air and the hardware ray tracing in it, the last things
/// done, in the log; with `VICTORY_HANG_REMOVE=1` the host device is removed
/// and the run ends with the device-removed data (`host::hang`).
#[cfg(windows)]
pub fn hang_report() {
    host::hang::report();
}

/// The kernel is about to read title memory `[at, at + len)` for the title
/// (a file written, a datagram sent): memory the card owns there
/// (`crate::cardall`) is given back first, its bytes in title memory and
/// its guards off (`cardall::kernel_access`; writes: `kernel_writing`).
#[cfg(windows)]
pub fn kernel_reading(at: usize, len: usize) {
    cardall::kernel_access(at, len);
}

/// The title's presents so far, the draws run on the host so far, and the
/// draws, mesh dispatches and dispatches recorded but not run there (no host
/// pipeline yet) so far: the scripted input's clocks start from them (the
/// first present; draws a frame, less those dropped, as "the title draws its
/// world", `victory_hle::modules::gameinput`). Three relaxed loads.
#[cfg(windows)]
pub fn frame_progress() -> (u64, u64, u64) {
    (queue::title_presents(), draw::drawn(), draw::dropped_total())
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use soft::{
    Coming, SoftHooks, soft_counts, soft_pages_level, soft_told, title_memory_asking, title_memory_coming, title_memory_leaving, title_memory_soft,
    title_memory_soft_mapped, title_memory_soft_shown, title_memory_there, title_memory_unchanged, use_soft_pages, use_soft_pages_batch,
};
/// DirectStorage's bytes are at an address the title sees them at (counts,
/// diagnostics builds: `late`).
#[cfg(all(windows, feature = "diagnostics"))]
pub use late::landed as title_memory_landed;
#[cfg(windows)]
pub use synctell::{Telling, title_memory_telling};
#[cfg(windows)]
pub use texback::waiting_now as texback_waiting;
#[cfg(windows)]
pub use watch::{
    kernel_writing, title_memory_allocated, title_memory_freed, title_memory_reading, title_memory_remapped,
    title_memory_remapping, title_memory_splitting, title_memory_unmapping, title_memory_written,
    title_memory_gpu_only, title_memory_streamed, title_memory_write_combined, writing as kernel_will_write,
};
