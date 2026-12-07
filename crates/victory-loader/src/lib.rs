//! Runs a title's original x86-64 code natively, inside our process.
//!
//! Xbox Series X|S executables are x86-64 PE32+ images built for a Zen 2
//! CPU, so the machine code needs no translation. What differs is the
//! platform underneath, so the loader's job is to:
//!
//! 1. [`prepare()`] a lightly patched copy of the image (pure, portable): mark
//!    it as a DLL, remove its entry point and import directory, and detach
//!    its TLS callbacks, so the Windows loader maps it, relocates it,
//!    allocates its static TLS and registers its unwind tables, but runs
//!    none of its code and resolves none of its imports;
//! 2. load that copy as a real module (debuggers, profilers, crash dumps
//!    and stack walks all see it); this step is Windows-only;
//! 3. map the DLLs the title ships beside it the same way
//!    (`load_title_dlls`);
//! 4. bind every import ourselves through an [`ImportResolver`], our
//!    runtime (`victory-hle`), the host or the title's DLLs, and route
//!    anything unresolved to a generated stub that reports exactly what
//!    was called;
//! 5. initialise the title's DLLs, then run TLS callbacks and the entry
//!    point on a thread with the stack size the image asks for; from then
//!    on, pass every thread start and end on to the attached images.

/// A fixed benchmark route the game's script natives take the player along
/// once the world is in (`VICTORY_BENCH_ROUTE=downtown|drive|night|file:<path>`),
/// or the player's position recorded as a route (`VICTORY_BENCH_ROUTE_RECORD`);
/// nothing hooked without them.
#[cfg(windows)]
pub mod bench_route;
#[cfg(windows)]
mod console_insn;
pub mod constant_ring;
mod crash;
#[cfg(windows)]
pub mod descriptor_sites;
pub mod dualsense;
pub mod frame_rate;
pub mod glass_ssr;
pub mod haptics;
#[cfg(windows)]
mod minidump;
#[cfg(windows)]
pub mod map_touch;
pub mod pad_effects;
pub mod prepare;
pub(crate) mod publish;
/// The title's range allocator: its slot rebuild under its lock, -1 no free
/// node (`VICTORY_RANGE_ALLOC_FIX`; off by default).
pub mod range_alloc;
pub mod resolution;
pub mod resolve;
pub mod rt_preset;
pub mod stream_limits;
pub mod queue_hook;
pub mod settings_hook;
pub mod stream_pump;
pub mod submit_merge;
/// The title's game tick calls ours first, for AMD Anti-Lag 2 and the tick
/// meter (`VICTORY_ANTILAG2`, `VICTORY_TICK_METER`; nothing hooked without
/// them).
pub mod tick_hook;
/// The title's buffer calls and table fills detoured to ours
/// (`VICTORY_CARD_CLASS`; off by default).
pub mod title_buffers;
pub mod title_quality;
/// The view finish job leaves out an object its instance map lacks instead
/// of turning for ever (`VICTORY_VIEW_FINISH_FIX`; off by default).
pub mod view_finish;
// (In any build: `VICTORY_PROFILE` samples the release build too, nothing
// started without it.)
#[cfg(windows)]
mod profile;
#[cfg(windows)]
mod stacks;
#[cfg(windows)]
mod threads;
#[cfg(windows)]
mod thunks;
#[cfg(windows)]
mod tls;
#[cfg(windows)]
mod ps5_rumble;
#[cfg(windows)]
mod vehicle_notch;
/// The title's TLS index and its rewritten TLS-array loads, for code of
/// ours that reads the title's thread-local data or compares its code.
#[cfg(windows)]
pub use tls::{image_tls_index, is_redirected_load, is_tls_load, redirect_code, same_code};
#[cfg(windows)]
pub mod write_sites;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use crash::{
    locate, log_crash, log_crashes_to, note_title_output, report_crashes, report_unhandled,
};
#[cfg(windows)]
pub use minidump::{report_hangs_with, watch_for_hangs, write_dumps_to};
#[cfg(all(windows, feature = "diagnostics"))]
pub use crash::save_on_crash;
pub use prepare::{PrepareError, PreparedImage, prepare};
pub use resolve::{ImportResolver, Provenance, Resolution};
#[cfg(windows)]
pub use stacks::{dump_stacks, dump_stacks_on_schedule};
#[cfg(windows)]
pub use profile::profile_on_schedule;
#[cfg(windows)]
pub use threads::{disable_thread_calls, set_before_thread_shutdown};
#[cfg(windows)]
pub use thunks::{UnimplementedPolicy, unimplemented_call_count};
#[cfg(windows)]
pub use windows::{
    BindReport, LoadedImage, MissingImport, WithTitleDlls, load, load_title_dll, load_title_dlls,
};

/// `DLL_PROCESS_ATTACH`, for TLS callbacks.
pub const DLL_PROCESS_ATTACH: u32 = 1;
/// `DLL_PROCESS_DETACH`.
pub const DLL_PROCESS_DETACH: u32 = 0;
