//! AMD FidelityFX frame generation (FSR frame interpolation) on top of the
//! PC FSR upscaler (`victory_hle::modules::fidelityfx`). Opt-in:
//! `VICTORY_FSR_FRAMEGEN=1` (`0` off; unset: what the menu saved last, off
//! by default), and only with the PC upscaler (-Fsr3/-Fsr4K), whose
//! dispatch has the depth, motion vectors and camera values it needs.
//!
//! Pieces:
//! - [`use_dir`]: `amd_fidelityfx_framegeneration_dx12.dll` from the same
//!   folder as the upscaler (`VICTORY_FIDELITYFX_DIR`). Missing, a warning
//!   says which file of which release to copy there, and the run upscales
//!   only.
//! - The presenter (`crate::host`) makes its swap chain through the DLL
//!   ([`Swap::create`]): FFX's frame-interpolation swap chain, which stands
//!   in for the DXGI one (same buffers, same `Present`), presents the real
//!   frames and the generated ones in between on its own thread, and paces
//!   them.
//! - [`prepare`], called by the upscaler bridge right after it recorded the
//!   title's upscaling on the title's list: the same depth and motion
//!   vectors in the same states, the jitter, the frame time and the camera
//!   values go to FFX's prepare pass on that list, with the title's camera
//!   pose read from its velocity pass ([`camera`]). The frame generation
//!   context is made at the first one, for the swap chain's size and format
//!   and the upscaler's flags and largest render size.
//! - Per present ([`Swap::before_present`]): the configuration (on or off,
//!   the frame number, the picture's rectangle in the buffer); generation
//!   runs for a present only when a prepare was recorded for it (the title's
//!   menus and loading screens skip the upscaler: they are shown as they are).
//!   The menu's switch ([`crate::live::FRAMEGEN`]) turns it on and off from
//!   one frame to the next; the swap chain stays FFX's.
//! - Our overlay is drawn into a texture of its own that FFX lays over each
//!   presented frame, real and generated ([`Swap::overlay`]), so it is not
//!   interpolated. The title's HUD is kept out of interpolation by the
//!   picture as it was before the title's UI composite, given to FFX as the
//!   HUD-less picture ([`hudless_on`], [`capture_hudless`], [`Swap::hudless`]);
//!   where the title presents its interface on a display plane of its own
//!   (a 2560x1440 output), by the base plane ([`base_plane_on`]).
//! - Switches, all off by default: `VICTORY_FSR_FG_ASYNC=1` generation on
//!   async compute ([`async_on`]), `VICTORY_FSR_FG_HUDLESS=1` the base plane
//!   as the HUD-less picture, `VICTORY_FRAMEGEN_EMA=1` a smoothed frame time
//!   for the prepare pass ([`ema_on`]).
//!
//! The FFI below is written by hand after the public API headers of AMD's
//! FidelityFX SDK v2.4.0 (`ffx_api.h`, `ffx_api_types.h`,
//! `ffx_framegeneration.h`, `dx12/ffx_api_framegeneration_dx12.h`;
//! Copyright (c) Advanced Micro Devices, Inc., MIT licence): type ids and
//! the layouts of the few descriptions used, nothing else of the headers.

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// The DLL frame generation needs, next to the upscaler's.
pub const DLL: &str = "amd_fidelityfx_framegeneration_dx12.dll";
/// Where it comes from: the release the folder's other two DLLs are of.
pub const SOURCE: &str = "AMD FidelityFX SDK v2.4.0 (github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK, release v2.4.0), file Kits/FidelityFX/signedbin/amd_fidelityfx_framegeneration_dx12.dll";

/// The API's type ids and descriptions (see the module's note).
#[allow(dead_code)]
mod ffi {
    use std::ffi::c_void;

    pub const OK: u32 = 0;
    pub const UNKNOWN_DESCTYPE: u32 = 2;
    pub const NO_PROVIDER: u32 = 4;
    pub const PARAMETER: u32 = 6;
    pub const NO_SUPPORT_NEW_DESCTYPE: u32 = 7;

    pub const BACKEND_DX12: u64 = 2;
    pub const GET_VERSIONS: u64 = 4;
    pub const OVERRIDE_VERSION: u64 = 5;
    pub const GET_PROVIDER_VERSION: u64 = 6;

    pub const CREATE_FRAMEGENERATION: u64 = 0x2_0001;
    pub const CONFIGURE_FRAMEGENERATION: u64 = 0x2_0002;
    pub const DISPATCH_FRAMEGENERATION: u64 = 0x2_0003;
    pub const PREPARE: u64 = 0x2_0004;
    pub const PREPARE_V2: u64 = 0x2_000c;
    pub const CREATE_FRAMEGENERATION_VERSION: u64 = 0x2_000e;
    /// 4.0.2, as `(major << 22) | (minor << 12) | patch`.
    pub const FRAMEGENERATION_VERSION: u32 = (4 << 22) | 2;

    pub const SWAPCHAIN_FOR_HWND: u64 = 0x3_0006;
    pub const SWAPCHAIN_REGISTER_UI: u64 = 0x3_0002;
    pub const SWAPCHAIN_WAIT_FOR_PRESENTS: u64 = 0x3_0007;
    pub const SWAPCHAIN_VERSION: u64 = 0x3_000b;
    /// 4.0.0.
    pub const SWAPCHAIN_DX12_VERSION: u32 = 4 << 22;
    /// A setting of the swap chain by key (`..._KEYVALUE_DX12`), and the key
    /// of its pacing's tuning (`FFX_API_CONFIGURE_FG_SWAPCHAIN_KEY_FRAMEPACINGTUNING`).
    pub const SWAPCHAIN_KEY_VALUE: u64 = 0x3_0008;
    pub const KEY_FRAME_PACING_TUNING: u64 = 2;

    // Creation flags of frame generation (bits 1 to 4 are the upscaler's).
    /// `FFX_FRAMEGENERATION_ENABLE_ASYNC_WORKLOAD_SUPPORT`: the context may
    /// run generation on async compute when a configuration allows it.
    pub const ASYNC_WORKLOAD_SUPPORT: u32 = 1 << 0;
    pub const DISPLAY_RESOLUTION_MOTION_VECTORS: u32 = 1 << 1;
    pub const MOTION_VECTORS_JITTER_CANCELLATION: u32 = 1 << 2;
    pub const DEPTH_INVERTED: u32 = 1 << 3;
    pub const DEPTH_INFINITE: u32 = 1 << 4;
    pub const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;

    // Composition of the UI texture.
    pub const UI_PREMULTIPLIED: u32 = 1 << 0;
    pub const UI_DOUBLE_BUFFERED: u32 = 1 << 1;

    // Resource description values.
    pub const TEXTURE_2D: u32 = 2;
    pub const USAGE_RENDER_TARGET: u32 = 1;
    pub const STATE_PIXEL_COMPUTE_READ: u32 = 0x4 | 0x8;
    pub const STATE_COMPUTE_READ: u32 = 0x4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Header {
        pub kind: u64,
        pub next: *mut Header,
    }

    impl Header {
        pub const fn new(kind: u64) -> Header {
            Header {
                kind,
                next: std::ptr::null_mut(),
            }
        }
    }

    /// A resource, its description (type, format, width, height, depth,
    /// mips, flags, usage) and its state.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Resource {
        pub resource: *mut c_void,
        pub description: [u32; 8],
        pub state: u32,
    }

    impl Resource {
        pub const EMPTY: Resource = Resource {
            resource: std::ptr::null_mut(),
            description: [0; 8],
            state: 0,
        };
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub width: i32,
        pub height: i32,
    }

    #[repr(C)]
    pub struct Backend {
        pub header: Header,
        pub device: *mut c_void,
    }

    #[repr(C)]
    pub struct Version {
        pub header: Header,
        pub version: u32,
    }

    #[repr(C)]
    pub struct OverrideVersion {
        pub header: Header,
        pub id: u64,
    }

    #[repr(C)]
    pub struct GetVersions {
        pub header: Header,
        pub create_kind: u64,
        pub device: *mut c_void,
        pub count: *mut u64,
        pub ids: *mut u64,
        pub names: *mut *const std::ffi::c_char,
    }

    #[repr(C)]
    pub struct ProviderVersion {
        pub header: Header,
        pub id: u64,
        pub name: *const std::ffi::c_char,
    }

    #[repr(C)]
    pub struct CreateFrameGeneration {
        pub header: Header,
        pub flags: u32,
        pub display_size: [u32; 2],
        pub max_render_size: [u32; 2],
        pub back_buffer_format: u32,
    }

    pub type Generate = unsafe extern "C" fn(*mut DispatchFrameGeneration, *mut c_void) -> u32;
    pub type PresentCallback = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;

    #[repr(C)]
    pub struct ConfigureFrameGeneration {
        pub header: Header,
        pub swap_chain: *mut c_void,
        pub present_callback: Option<PresentCallback>,
        pub present_callback_context: *mut c_void,
        pub generate: Option<Generate>,
        pub generate_context: *mut c_void,
        pub enabled: bool,
        pub allow_async: bool,
        pub hudless: Resource,
        pub flags: u32,
        pub only_generated: bool,
        pub rect: Rect,
        pub frame: u64,
    }

    /// What the swap chain asks the generation callback to record.
    #[repr(C)]
    pub struct DispatchFrameGeneration {
        pub header: Header,
        pub list: *mut c_void,
        pub present_color: Resource,
        pub outputs: [Resource; 4],
        pub generated: u32,
        pub reset: bool,
        pub transfer_function: u32,
        pub luminance: [f32; 2],
        pub rect: Rect,
        pub frame: u64,
    }

    /// The prepare pass, as the SDK first had it (no camera vectors).
    #[repr(C)]
    pub struct Prepare {
        pub header: Header,
        pub frame: u64,
        pub flags: u32,
        pub list: *mut c_void,
        pub render_size: [u32; 2],
        pub jitter: [f32; 2],
        pub motion_scale: [f32; 2],
        pub frame_time_ms: f32,
        pub reset: bool,
        pub near: f32,
        pub far: f32,
        pub fov: f32,
        pub meters: f32,
        pub depth: Resource,
        pub motion: Resource,
    }

    /// The prepare pass with the camera's position and axes.
    #[repr(C)]
    pub struct PrepareV2 {
        pub v1: Prepare,
        pub position: [f32; 3],
        pub up: [f32; 3],
        pub right: [f32; 3],
        pub forward: [f32; 3],
    }

    #[repr(C)]
    pub struct SwapChainForHwnd {
        pub header: Header,
        pub swap_chain: *mut *mut c_void,
        pub hwnd: *mut c_void,
        pub desc: *mut c_void,
        pub fullscreen: *mut c_void,
        pub factory: *mut c_void,
        pub queue: *mut c_void,
    }

    #[repr(C)]
    pub struct RegisterUi {
        pub header: Header,
        pub ui: Resource,
        pub flags: u32,
    }

    /// `ffxConfigureDescFrameGenerationSwapChainKeyValueDX12`.
    #[repr(C)]
    pub struct KeyValue {
        pub header: Header,
        pub key: u64,
        pub value: u64,
        pub data: *mut c_void,
    }

    /// `FfxApiSwapchainFramePacingTuning` (the swap chain copies it).
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct PacingTuning {
        pub safety_margin_ms: f32,
        pub variance_factor: f32,
        pub allow_hybrid_spin: bool,
        pub hybrid_spin_time: u32,
        pub allow_wait_for_single_object_on_fence: bool,
    }

    impl PacingTuning {
        /// The SDK's defaults.
        pub const SDK: PacingTuning = PacingTuning {
            safety_margin_ms: 0.1,
            variance_factor: 0.1,
            allow_hybrid_spin: false,
            hybrid_spin_time: 2,
            allow_wait_for_single_object_on_fence: false,
        };
    }

    const _: () = assert!(size_of::<Resource>() == 48);
    const _: () = assert!(size_of::<CreateFrameGeneration>() == 40);
    const _: () = assert!(size_of::<ConfigureFrameGeneration>() == 144);
    const _: () = assert!(std::mem::offset_of!(ConfigureFrameGeneration, hudless) == 64);
    const _: () = assert!(std::mem::offset_of!(ConfigureFrameGeneration, rect) == 120);
    const _: () = assert!(std::mem::offset_of!(DispatchFrameGeneration, reset) == 268);
    const _: () = assert!(size_of::<DispatchFrameGeneration>() == 312);
    const _: () = assert!(std::mem::offset_of!(Prepare, list) == 32);
    const _: () = assert!(std::mem::offset_of!(Prepare, near) == 72);
    const _: () = assert!(std::mem::offset_of!(Prepare, depth) == 88);
    const _: () = assert!(size_of::<Prepare>() == 184);
    const _: () = assert!(size_of::<PrepareV2>() == 232);
    const _: () = assert!(size_of::<SwapChainForHwnd>() == 64);
    const _: () = assert!(size_of::<RegisterUi>() == 72);
    const _: () = assert!(size_of::<KeyValue>() == 40);
    const _: () = assert!(size_of::<PacingTuning>() == 20);
    const _: () = assert!(std::mem::offset_of!(PacingTuning, allow_hybrid_spin) == 8);
    const _: () = assert!(std::mem::offset_of!(PacingTuning, hybrid_spin_time) == 12);
    const _: () = assert!(std::mem::offset_of!(PacingTuning, allow_wait_for_single_object_on_fence) == 16);
}

pub use ffi::Resource;

type Create = unsafe extern "C" fn(*mut *mut c_void, *mut ffi::Header, *const c_void) -> u32;
type Destroy = unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> u32;
type Call = unsafe extern "C" fn(*mut *mut c_void, *mut ffi::Header) -> u32;

struct Api {
    _library: Library,
    create: Create,
    destroy: Destroy,
    configure: Call,
    dispatch: Call,
    /// The frame generation provider asked for (the newest FSR 3.1), and
    /// its name; `None`: the DLL's default.
    provider: Option<(u64, String)>,
}

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference LoadLibraryExW returned.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a loaded module's code and its handle.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

static API: OnceLock<Api> = OnceLock::new();

/// What this run's frame generation is, for the menu and the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    /// Not asked for.
    Off,
    /// Asked for without the PC upscaler.
    NoUpscaler,
    /// Asked for; the DLL is not in the folder (its path).
    Missing(PathBuf),
    /// Asked for; the DLL or its swap chain failed (why).
    Failed(String),
    /// The DLL is loaded; no swap chain yet.
    Loaded,
    /// The swap chain is FFX's: generation switches from frame to frame.
    Ready,
}

static STATUS: Mutex<Status> = Mutex::new(Status::Off);

fn set_status(status: Status) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = status;
}

pub(crate) fn status() -> Status {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Whether the frame generation DLL is loaded: [`Swap::create`] then asks
/// FFX for its swap chain.
pub(crate) fn loaded() -> bool {
    API.get().is_some()
}

/// `VICTORY_FSR_FRAMEGEN` (`1` on, `0` off), else what the menu saved
/// (`fsr_framegen`), else off.
fn parse_asked(variable: Option<&str>, saved: Option<&str>) -> bool {
    match variable.map(str::trim) {
        Some(v) if !v.is_empty() => v != "0",
        _ => saved.is_some_and(|v| v.trim() == "1"),
    }
}

/// Whether this run asks for frame generation (read once).
pub fn asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| {
        parse_asked(
            std::env::var("VICTORY_FSR_FRAMEGEN").ok().as_deref(),
            crate::overlay::saved("fsr_framegen").as_deref(),
        )
    })
}

/// Frame generation was asked for but the run has no PC upscaler.
pub fn no_upscaler() {
    if asked() {
        tracing::warn!(
            "FidelityFX frame generation was asked for (VICTORY_FSR_FRAMEGEN) but the run has no PC FSR upscaler (-Fsr3 or -Fsr4K, VICTORY_FSR_4K), whose depth and motion vectors it needs: not used"
        );
        set_status(Status::NoUpscaler);
    }
}

/// Loads the frame generation DLL from `dir` (the upscaler's folder) if
/// frame generation is asked for. Without it, says what to copy there.
pub fn use_dir(dir: &Path) {
    // (Asked for or not: the swap chain is FFX's from the start of a run with
    // the upscaler, so the menu turns generation on while playing.)
    if API.get().is_some() {
        return;
    }
    let path = dir.join(DLL);
    if !path.is_file() && !asked() {
        return;
    }
    if !path.is_file() {
        tracing::warn!(
            folder = %dir.display(),
            file = DLL,
            from = SOURCE,
            "FidelityFX frame generation was asked for (VICTORY_FSR_FRAMEGEN) but its DLL is not in the FidelityFX folder: upscaling only. Copy the file named here from the release named here into that folder"
        );
        set_status(Status::Missing(path));
        return;
    }
    match load(&path) {
        Ok(api) => {
            let provider = api
                .provider
                .as_ref()
                .map_or("the DLL's default", |(_, name)| name.as_str())
                .to_owned();
            if API.set(api).is_ok() {
                tracing::info!(folder = %dir.display(), provider, "FidelityFX: frame generation loaded; the swap chain is made through it");
                set_status(Status::Loaded);
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "FidelityFX frame generation could not be used: upscaling only");
            set_status(Status::Failed(e));
        }
    }
}

fn load(path: &Path) -> Result<Api, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a NUL-terminated full path; its own folder and System32 only.
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(format!(
            "{DLL} did not load ({})",
            std::io::Error::last_os_error()
        ));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL} has no {}", name.to_string_lossy()))
    };
    // SAFETY: the API's exports, with its signatures.
    let (create, destroy, configure, query, dispatch) = unsafe {
        (
            std::mem::transmute::<*const c_void, Create>(find(c"ffxCreateContext")?),
            std::mem::transmute::<*const c_void, Destroy>(find(c"ffxDestroyContext")?),
            std::mem::transmute::<*const c_void, Call>(find(c"ffxConfigure")?),
            std::mem::transmute::<*const c_void, Call>(find(c"ffxQuery")?),
            std::mem::transmute::<*const c_void, Call>(find(c"ffxDispatch")?),
        )
    };
    let device = crate::host::host()
        .ok_or("there is no host GPU")?
        .device
        .clone();
    let offered = versions(query, &device);
    tracing::info!(
        offered = ?offered.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(),
        "FidelityFX: frame generation versions the SDK offers this adapter"
    );
    // (FSR 4's generation where the SDK offers it for the card, with a fixed
    // camera in place of the one the title's upscaling does not give: seen
    // from above, 3.1 left a faint second copy of cars and people on the road
    // beside them. `VICTORY_FRAMEGEN_VERSION=3`: 3.1.)
    let four = std::env::var_os("VICTORY_FRAMEGEN_VERSION").is_none_or(|v| v != "3");
    let newest = offered.iter().position(|(_, name)| name.starts_with("4.")).filter(|_| four);
    let provider = newest.or_else(|| choose(&offered)).map(|at| offered[at].clone());
    if newest.is_some() {
        PREPARE_V2.store(true, Relaxed);
    }
    if provider.is_none() {
        tracing::warn!(
            "FidelityFX: no FSR 3.1 frame generation offered; the DLL's default is used, without the camera position it may want (the upscaler's dispatch has none)"
        );
    }
    Ok(Api {
        _library: library,
        create,
        destroy,
        configure,
        dispatch,
        provider,
    })
}

/// The frame generation versions offered for the device: ids and names.
fn versions(query: Call, device: &ID3D12Device) -> Vec<(u64, String)> {
    let mut count = 0u64;
    let mut q = ffi::GetVersions {
        header: ffi::Header::new(ffi::GET_VERSIONS),
        create_kind: ffi::CREATE_FRAMEGENERATION,
        device: device.as_raw(),
        count: &mut count,
        ids: null_mut(),
        names: null_mut(),
    };
    // SAFETY: a version query naming the host device.
    if unsafe { query(null_mut(), &mut q.header) } != ffi::OK || count == 0 {
        return Vec::new();
    }
    let mut ids = vec![0u64; count as usize];
    let mut names = vec![null::<c_char>(); count as usize];
    (q.ids, q.names) = (ids.as_mut_ptr(), names.as_mut_ptr());
    // SAFETY: as above, with room for `count` entries.
    if unsafe { query(null_mut(), &mut q.header) } != ffi::OK {
        return Vec::new();
    }
    ids.into_iter()
        .zip(names)
        .take(count as usize)
        .filter(|(_, n)| !n.is_null())
        // SAFETY: NUL-terminated names the DLL keeps.
        .map(|(id, n)| {
            (
                id,
                unsafe { CStr::from_ptr(n) }.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// `3.1.6` → 6; any other version (`4.0.2`, `3.10.0`) → `None`.
fn fsr_3_1_patch(name: &str) -> Option<u32> {
    let name = name.trim();
    let name = match name.get(..3) {
        Some(head) if head.eq_ignore_ascii_case("fsr") => name[3..].trim_start(),
        _ => name,
    };
    let name = name.strip_prefix(['v', 'V']).unwrap_or(name);
    let patch = name.strip_prefix("3.1.")?;
    let digits = patch.len() - patch.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    patch[..digits].parse().ok()
}

/// The newest FSR 3.1 frame generation offered: it works from the depth and
/// motion vectors the upscaler has; FSR 4's wants the camera's position and
/// axes, which the title's upscaling does not give.
fn choose(offered: &[(u64, String)]) -> Option<usize> {
    offered
        .iter()
        .enumerate()
        .filter_map(|(at, (_, name))| fsr_3_1_patch(name).map(|patch| (patch, at)))
        .max_by_key(|&(patch, _)| patch)
        .map(|(_, at)| at)
}

/// The FFX surface format of a swap chain format.
fn surface_format(format: DXGI_FORMAT) -> Option<u32> {
    Some(match format {
        DXGI_FORMAT_R16G16B16A16_FLOAT => 4,
        DXGI_FORMAT_R8G8B8A8_UNORM => 10,
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => 12,
        DXGI_FORMAT_B8G8R8A8_UNORM => 14,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => 15,
        DXGI_FORMAT_R10G10B10A2_UNORM => 17,
        _ => return None,
    })
}

/// Frame generation's creation flags from the upscaler's (the same bits for
/// motion vectors at display resolution, jitter cancellation, inverted and
/// infinite depth) and the swap chain's format (scRGB is HDR).
fn create_flags(upscaler: u32, format: DXGI_FORMAT) -> u32 {
    let shared = ffi::DISPLAY_RESOLUTION_MOTION_VECTORS
        | ffi::MOTION_VECTORS_JITTER_CANCELLATION
        | ffi::DEPTH_INVERTED
        | ffi::DEPTH_INFINITE;
    let hdr = if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        ffi::HIGH_DYNAMIC_RANGE
    } else {
        0
    };
    (upscaler & shared) | hdr
}

/// Generation on FFX's async compute queue (`allowAsyncWorkloads`) in place
/// of the drawing queue: `VICTORY_FSR_FG_ASYNC=1` (upstream's name,
/// `VICTORY_FSR_FRAMEGEN_ASYNC=1`, too); off by default, read once. Upstream
/// #87 (5ecd19d, an RX 6800, FSR 3.1): with it off the card stood idle about
/// 2.6 ms a frame waiting for the interpolation; on, 1.1 ms. With it the
/// contexts are made able to run there, and the HUD-less picture is kept
/// for compute reads only and in two copies used in turn ([`Swap::hudless`]):
/// handed over with pixel reads in its state the device was removed at the
/// first async present (upstream's finding).
fn async_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = async_switch(
            std::env::var("VICTORY_FSR_FG_ASYNC").ok().as_deref(),
            std::env::var("VICTORY_FSR_FRAMEGEN_ASYNC").ok().as_deref(),
        );
        if on {
            tracing::info!("FidelityFX frame generation on async compute (VICTORY_FSR_FG_ASYNC=1): the HUD-less picture is given for compute reads, in two copies");
        }
        on
    })
}

fn async_switch(ours: Option<&str>, upstream: Option<&str>) -> bool {
    [ours, upstream].into_iter().flatten().any(|v| v.trim() == "1")
}

/// The creation flag [`async_on`] adds.
fn async_flag() -> u32 {
    if async_on() { ffi::ASYNC_WORKLOAD_SUPPORT } else { 0 }
}

/// What a frame generation context is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    display: (u32, u32),
    format: u32,
    flags: u32,
    max_render: [u32; 2],
}

/// A frame generation context. The handle is boxed: its address is the
/// generation callback's context.
struct Generator {
    handle: Box<*mut c_void>,
    key: Key,
}

impl Generator {
    fn slot(&mut self) -> *mut *mut c_void {
        &mut *self.handle
    }
}

/// The swap chain as frame generation sees it.
#[derive(Clone, Copy)]
struct Display {
    swap_chain: usize,
    size: (u32, u32),
    format: DXGI_FORMAT,
}

#[derive(Default)]
struct State {
    /// The swap chain context (boxed: its address is passed to every call).
    swap: Option<Box<*mut c_void>>,
    display: Option<Display>,
    current: Option<Generator>,
    /// Replaced contexts, with the frame they were replaced at: title lists
    /// recorded before may still run their prepare passes, so they go a few
    /// frames later.
    retired: Vec<(Generator, u64)>,
    /// A creation refused for this key is not asked again each frame.
    refused: Option<Key>,
    /// Generation ran for the last present.
    was_on: bool,
}

// SAFETY: FFX context handles and a swap chain address, used under the lock.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's reset (a camera cut), taken by the next generation.
static RESET: AtomicBool = AtomicBool::new(false);
/// The title frame (present number) of the last prepare, and prepares since
/// the last present.
static PREPARED_FOR: AtomicU64 = AtomicU64::new(0);
static PREPARES: AtomicU64 = AtomicU64::new(0);
/// The number of the last pass recorded.
static PREPARE_ID: AtomicU64 = AtomicU64::new(0);

/// The list with prepare pass `id` is being submitted. Lists are translated
/// ahead of the presents before them: numbered by the present it was recorded
/// at, a pass was put with another frame's picture (motion of one frame over
/// the pixels of another), or two had one number.
pub(crate) fn submitted_prepare(id: u64) {
    PREPARED_FOR.store(id, Relaxed);
    PREPARES.fetch_add(1, Relaxed);
}
/// The prepare pass is sent with the camera vectors (the DLL refused the
/// first form).
static PREPARE_V2: AtomicBool = AtomicBool::new(false);

/// Whether the frame time given to the prepare pass is the wall-clock time
/// between prepare passes, smoothed (`VICTORY_FRAMEGEN_EMA=1`, upstream #101,
/// 9119aba; off by default: the title's own frame time, as before). Read
/// once. (FFX's swap chain paces its presents by its own clock, a moving
/// average of the times between interpolations, not by this value: SDK
/// `FrameInterpolationSwapchainDX12.cpp`, `interpolationThread`. The value is
/// the generation's own input; what it does with it is not documented beyond
/// "time elapsed since the last frame".)
fn ema_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_FRAMEGEN_EMA").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("FidelityFX frame generation: the prepare pass is given the smoothed time between prepare passes as its frame time (VICTORY_FRAMEGEN_EMA=1)");
        }
        on
    })
}

/// The smoothing state of [`ema_step`].
struct Smoothed {
    last: Option<Instant>,
    ema_ms: f32,
}

static SMOOTHED: Mutex<Smoothed> = Mutex::new(Smoothed { last: None, ema_ms: 0.0 });

/// One step of the smoothed frame time: the wall-clock time between prepares
/// when it is plausible (2 to 500 ms), else `raw_ms`, clamped to 4 to 200 ms;
/// bounded to 0.5 to 1.75 times the value before and moved a quarter of the
/// way there; `reset` (a cut, a new context) starts again from the sample.
fn ema_step(raw_ms: f32, measured_ms: Option<f32>, reset: bool, ema: &mut f32) -> f32 {
    let raw = measured_ms
        .filter(|ms| (2.0..=500.0).contains(ms))
        .unwrap_or(raw_ms)
        .clamp(4.0, 200.0);
    if reset || *ema <= 0.0 {
        *ema = raw;
    } else {
        let bounded = raw.clamp(*ema * 0.5, *ema * 1.75);
        *ema += 0.25 * (bounded - *ema);
    }
    *ema
}

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

pub(crate) mod camera;

/// Time spent in frame generation's calls (nanoseconds) since the last
/// frame generation line, by [`Spent`]: prepare passes (title threads),
/// configuring and the HUD-less copy (the presenting thread), the generation
/// callback inside FFX's `Present`, and of that the wait for [`CALLS`].
static SPENT: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const PREPARING: usize = 0;
const CONFIGURING: usize = 1;
const HUDLESS_COPY: usize = 2;
const GENERATING: usize = 3;
const GENERATION_LOCK: usize = 4;

/// Adds the time from its making to its end to [`SPENT`]`[.0]`.
struct Spent(usize, Instant);

impl Spent {
    fn start(what: usize) -> Spent {
        Spent(what, Instant::now())
    }
}

impl Drop for Spent {
    fn drop(&mut self) {
        SPENT[self.0].fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// Whether the presenter times its `Present` for the frame generation line:
/// generation switched on (nothing is timed with it off).
pub(crate) fn timing() -> bool {
    API.get().is_some() && crate::live::FRAMEGEN.get()
}

/// Every call on a frame generation context, one at a time: the prepare pass
/// (a title thread, recording its list), the generation (inside the swap
/// chain's `Present`, on the presenting thread, through [`generate`]),
/// configuring, making and letting go. The SDK says these are not safe to
/// run at once, and they are not: its backend appends the context's GPU jobs
/// to one array without a lock, and a prepare beside a generation left a job
/// without its pipeline (an access violation in the DLL reading it,
/// play-20261128-001034 and -001000, a few seconds after the first prepare).
/// Taken after `STATE` where both are, never held across `Present` (the
/// generation takes it there).
static CALLS: Mutex<()> = Mutex::new(());

fn serialized<R>(f: impl FnOnce() -> R) -> R {
    thread_local! {
        /// This thread holds [`CALLS`] (FFX calling back into us from inside
        /// a call of ours goes on without waiting for itself).
        static HOLDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if HOLDING.get() {
        return f();
    }
    let _one = CALLS.lock().unwrap_or_else(|e| e.into_inner());
    HOLDING.set(true);
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            HOLDING.set(false);
        }
    }
    let _release = Release;
    f()
}

/// FFX's present asks for a generated frame: the title's reset goes with it,
/// then the dispatch on the context the callback was given, never beside
/// another call on it ([`CALLS`]).
unsafe extern "C" fn generate(
    params: *mut ffi::DispatchFrameGeneration,
    context: *mut c_void,
) -> u32 {
    let Some(api) = API.get() else {
        return ffi::NO_PROVIDER;
    };
    if params.is_null() || context.is_null() {
        return ffi::PARAMETER;
    }
    // (Timed to the end, the wait for the lock apart.)
    let spent = Spent::start(GENERATING);
    let began = spent.1;
    serialized(|| {
        SPENT[GENERATION_LOCK].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        // SAFETY: FFX passes its description; the context is a live
        // Generator's handle slot (contexts are taken off the callback
        // before they go).
        unsafe {
            if RESET.swap(false, Relaxed) {
                (*params).reset = true;
            }
            (api.dispatch)(context.cast(), &raw mut (*params).header)
        }
    })
}

/// What the upscaler bridge has for a prepare pass: the textures as it gave
/// them to the upscaler (host resources, the title's descriptions, FFX
/// states) and the dispatch's values.
pub struct PrepareInputs {
    pub depth: Resource,
    pub motion: Resource,
    pub render_size: [u32; 2],
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    /// Milliseconds.
    pub frame_time_ms: f32,
    pub reset: bool,
    pub near: f32,
    pub far: f32,
    /// Radians.
    pub fov: f32,
    pub meters: f32,
    /// The upscaler context's creation flags and largest render size.
    pub upscaler_flags: u32,
    pub max_render: [u32; 2],
}

/// Records frame generation's prepare pass on the list the title's upscaling
/// was just recorded on. False if it was not (frame generation off, no
/// swap chain of FFX's yet, a refusal).
pub fn prepare(list: &crate::external::Recording<'_>, inputs: &PrepareInputs) -> bool {
    let Some(api) = API.get() else { return false };
    if !crate::live::FRAMEGEN.get() {
        return false;
    }
    let _spent = Spent::start(PREPARING);
    let mut guard = state();
    let Some(state) = guard.as_mut() else {
        return false;
    };
    let Some(screen) = state.display else {
        return false;
    };
    let Some(format) = surface_format(screen.format) else {
        once!(
            warn,
            format = screen.format.0,
            "FidelityFX frame generation: the swap chain's format is not one it takes"
        );
        return false;
    };
    let key = Key {
        display: screen.size,
        format,
        flags: create_flags(inputs.upscaler_flags, screen.format) | async_flag(),
        max_render: inputs.max_render,
    };
    if state.current.as_ref().is_none_or(|g| g.key != key) {
        if state.refused == Some(key) {
            return false;
        }
        let frame = crate::queue::title_presents();
        if let Some(old) = state.current.take() {
            state.retired.push((old, frame));
        }
        match create_generator(api, key) {
            Ok(g) => {
                state.current = Some(g);
                // (A new context's smoothed frame time starts again.)
                SMOOTHED.lock().unwrap_or_else(|e| e.into_inner()).ema_ms = 0.0;
            }
            Err(code) => {
                tracing::warn!(
                    code,
                    ?key,
                    "FidelityFX refused the frame generation context: upscaling only"
                );
                state.refused = Some(key);
                return false;
            }
        }
    }
    let Some(generator) = state.current.as_mut() else {
        return false;
    };
    // (A number of the passes' own, one after the other as FFX wants them,
    // under the state's lock. Which present a pass is for is known when its
    // list is submitted: [`submitted_prepare`].)
    let frame = PREPARE_ID.load(Relaxed) + 1;
    // The camera of FSR 4's prepare pass: the title's pose of this frame
    // (`camera`), and a camera cut found from it resets as the title's own
    // reset does. (The dispatch's near and far planes, field of view and
    // frame time are the title's and go as they are.)
    let given = (PREPARE_V2.load(Relaxed) && camera::on()).then(|| {
        camera::for_prepare(
            inputs.render_size,
            inputs.jitter,
            inputs.fov,
            inputs.frame_time_ms,
        )
    });
    let cut = given.and_then(|g| g.cut);
    let reset = inputs.reset || cut.is_some();
    // The title gives no scale (0); its units are metres.
    let meters = if given.is_some() && (inputs.meters.is_nan() || inputs.meters <= 0.0) {
        1.0
    } else {
        inputs.meters
    };
    let pose = given.map_or(camera::Pose::FIXED, |g| g.pose);
    let frame_time_ms = if ema_on() {
        let mut smoothed = SMOOTHED.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let measured = smoothed.last.map(|before| now.duration_since(before).as_secs_f32() * 1000.0);
        smoothed.last = Some(now);
        ema_step(inputs.frame_time_ms, measured, reset, &mut smoothed.ema_ms)
    } else {
        inputs.frame_time_ms
    };
    let v1 = ffi::Prepare {
        header: ffi::Header::new(ffi::PREPARE),
        frame,
        flags: 0,
        list: list.commands().as_raw(),
        render_size: inputs.render_size,
        jitter: inputs.jitter,
        motion_scale: inputs.motion_scale,
        frame_time_ms,
        reset,
        near: inputs.near,
        far: inputs.far,
        fov: inputs.fov,
        meters,
        depth: inputs.depth,
        motion: inputs.motion,
    };
    let code = if PREPARE_V2.load(Relaxed) {
        prepare_v2(api, generator, v1, pose)
    } else {
        let mut v1 = v1;
        // SAFETY: a prepare description on a live context, recording on the
        // title's open host list; the textures are held by that list.
        let code = serialized(|| unsafe { (api.dispatch)(generator.slot(), &mut v1.header) });
        if code == ffi::UNKNOWN_DESCTYPE || code == ffi::NO_SUPPORT_NEW_DESCTYPE {
            tracing::warn!(
                code,
                "FidelityFX frame generation refused the prepare pass without camera vectors; sent from now on with them (the title's camera from its velocity pass, VICTORY_FRAMEGEN_CAMERA; fixed ones where there is none, which may cost quality)"
            );
            PREPARE_V2.store(true, Relaxed);
            prepare_v2(api, generator, v1, camera::Pose::FIXED)
        } else {
            code
        }
    };
    if code != ffi::OK {
        once!(
            warn,
            code,
            "FidelityFX frame generation refused the prepare pass; frames are not generated"
        );
        return false;
    }
    if reset {
        RESET.store(true, Relaxed);
    }
    PREPARE_ID.store(frame, Relaxed);
    list.prepared(frame);
    if let Some(cut) = cut {
        camera::say_cut(frame, cut, pose);
    }
    if frame.is_multiple_of(60) {
        tracing::info!(
            frame,
            render = ?inputs.render_size,
            jitter = ?inputs.jitter,
            motion_scale = ?inputs.motion_scale,
            frame_time_ms = inputs.frame_time_ms,
            frame_time_given_ms = frame_time_ms,
            reset = inputs.reset,
            near = inputs.near,
            far = inputs.far,
            fov = inputs.fov,
            meters = inputs.meters,
            v2 = PREPARE_V2.load(Relaxed),
            depth = ?inputs.depth.description,
            motion = ?inputs.motion.description,
            camera = ?given.map(|g| g.source),
            position = ?pose.position,
            forward = ?pose.forward,
            cut = ?cut,
            meters_given = meters,
            "FidelityFX frame generation: what a prepare pass is given"
        );
    }
    once!(info, frame, render = ?inputs.render_size, display = ?screen.size, "FidelityFX frame generation: first prepare pass recorded");
    true
}

/// The prepare pass with the camera `pose` (`camera::Pose::FIXED`: the
/// fixed one of before, `VICTORY_FRAMEGEN_CAMERA=0`).
fn prepare_v2(api: &Api, generator: &mut Generator, mut v1: ffi::Prepare, pose: camera::Pose) -> u32 {
    v1.header.kind = ffi::PREPARE_V2;
    let mut v2 = ffi::PrepareV2 {
        v1,
        position: pose.position,
        up: pose.up,
        right: pose.right,
        forward: pose.forward,
    };
    // SAFETY: as for the first form.
    serialized(|| unsafe { (api.dispatch)(generator.slot(), &mut v2.v1.header) })
}

fn create_generator(api: &Api, key: Key) -> Result<Generator, u32> {
    let device = crate::host::host().ok_or(ffi::NO_PROVIDER)?.device.clone();
    let attempt = |with_version: bool| -> Result<Generator, u32> {
        let mut version = ffi::Version {
            header: ffi::Header::new(ffi::CREATE_FRAMEGENERATION_VERSION),
            version: ffi::FRAMEGENERATION_VERSION,
        };
        let mut provider = ffi::OverrideVersion {
            header: ffi::Header::new(ffi::OVERRIDE_VERSION),
            id: api.provider.as_ref().map_or(0, |(id, _)| *id),
        };
        let mut backend = ffi::Backend {
            header: ffi::Header::new(ffi::BACKEND_DX12),
            device: device.as_raw(),
        };
        let mut create = ffi::CreateFrameGeneration {
            header: ffi::Header::new(ffi::CREATE_FRAMEGENERATION),
            flags: key.flags,
            display_size: [key.display.0, key.display.1],
            max_render_size: key.max_render,
            back_buffer_format: key.format,
        };
        create.header.next = &raw mut backend.header;
        let mut last = &raw mut backend.header;
        if api.provider.is_some() {
            // SAFETY: `last` is a live description of this frame.
            unsafe { (*last).next = &raw mut provider.header };
            last = &raw mut provider.header;
        }
        if with_version {
            // SAFETY: as above.
            unsafe { (*last).next = &raw mut version.header };
        }
        let mut handle = Box::new(null_mut::<c_void>());
        // SAFETY: a creation chain of live descriptions, read during the call.
        let code = serialized(|| unsafe { (api.create)(&mut *handle, &mut create.header, null()) });
        if code != ffi::OK {
            return Err(code);
        }
        Ok(Generator { handle, key })
    };
    let made = attempt(true).or_else(|code| {
        tracing::info!(
            code,
            "FidelityFX: frame generation refused its version description; asked again without"
        );
        attempt(false)
    })?;
    tracing::info!(
        display = ?key.display,
        max_render = ?key.max_render,
        format = key.format,
        flags = format_args!("{:#x}", key.flags),
        provider = api.provider.as_ref().map_or("default", |(_, n)| n.as_str()),
        "FidelityFX: frame generation context made"
    );
    Ok(made)
}

/// Turns a context's generation off and takes the callback off it (the swap
/// chain then shows real frames only until another is configured).
fn quiet(api: &Api, swap_chain: usize, generator: &mut Generator) {
    let mut c = configuration(
        swap_chain,
        null_mut(),
        false,
        0,
        ffi::Rect {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
        },
    );
    c.generate = None;
    // SAFETY: a configuration of a live context.
    let _ = serialized(|| unsafe { (api.configure)(generator.slot(), &mut c.header) });
}

/// `VICTORY_FRAMEGEN_DEBUG=1`: FFX's own debug view over each generated frame
/// (its motion vectors, what it holds for uncovered, the pictures it makes the
/// frame of) and marks where its history began anew. `2`: the marks of
/// history begun anew (camera cuts), tear lines and pacing lines (the debug
/// view is gone from frame generation 4).
fn debug_flags() -> u32 {
    static FLAGS: OnceLock<u32> = OnceLock::new();
    *FLAGS.get_or_init(|| debug_flags_of(std::env::var("VICTORY_FRAMEGEN_DEBUG").ok().as_deref()))
}

fn debug_flags_of(value: Option<&str>) -> u32 {
    const TEAR_LINES: u32 = 1 << 0;
    const RESET_INDICATORS: u32 = 1 << 1;
    const DEBUG_VIEW: u32 = 1 << 2;
    const PACING_LINES: u32 = 1 << 4;
    match value {
        Some("1") => RESET_INDICATORS | DEBUG_VIEW,
        Some("2") => TEAR_LINES | RESET_INDICATORS | PACING_LINES,
        _ => 0,
    }
}

/// `VICTORY_FRAMEGEN_PACING`: the tuning of the swap chain's pacing of the
/// presents (`FfxApiSwapchainFramePacingTuning`), the SDK's defaults unless
/// set: `sdk` (those: safety margin 0.1 ms, variance factor 0.1, no hybrid
/// spin, its time 2, no fence wait), `b` (AMD's "Tuning Set B", safety margin
/// 0.01 ms and variance factor 0.3: for a rate stuck low after a heavy
/// scene), and changes after either, comma separated:
/// `safety_margin_ms=<ms>`, `variance=<0..1>`, `hybrid_spin=<0|1>`,
/// `hybrid_spin_time=<n>`, `fence_wait=<0|1>` (`hybrid_spin` and
/// `fence_wait` sleep or wait on the fence where the SDK spins: less CPU
/// time, less precise). What is not understood is said and left out.
fn pacing() -> ffi::PacingTuning {
    static PACING: OnceLock<ffi::PacingTuning> = OnceLock::new();
    *PACING.get_or_init(|| {
        let (tuning, refused) = parse_pacing(std::env::var("VICTORY_FRAMEGEN_PACING").ok().as_deref().unwrap_or(""));
        if !refused.is_empty() {
            tracing::warn!(?refused, "FidelityFX frame generation: parts of VICTORY_FRAMEGEN_PACING not understood, left out");
        }
        tuning
    })
}

fn parse_pacing(value: &str) -> (ffi::PacingTuning, Vec<String>) {
    let mut tuning = ffi::PacingTuning::SDK;
    let mut refused = Vec::new();
    for part in value.split([',', ';', ' ']).map(str::trim).filter(|p| !p.is_empty()) {
        let (key, v) = part.split_once('=').map_or((part, ""), |(k, v)| (k.trim(), v.trim()));
        let number = || v.parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 0.0);
        let flag = || match v {
            "" | "1" | "on" | "true" => Some(true),
            "0" | "off" | "false" => Some(false),
            _ => None,
        };
        let understood = match key.to_ascii_lowercase().as_str() {
            "sdk" | "default" if v.is_empty() => {
                tuning = ffi::PacingTuning::SDK;
                true
            }
            "b" if v.is_empty() => {
                tuning.safety_margin_ms = 0.01;
                tuning.variance_factor = 0.3;
                true
            }
            "safety_margin_ms" | "margin" => number().map(|n| tuning.safety_margin_ms = n).is_some(),
            "variance" | "variance_factor" => number()
                .filter(|n| *n <= 1.0)
                .map(|n| tuning.variance_factor = n)
                .is_some(),
            "hybrid_spin" => flag().map(|f| tuning.allow_hybrid_spin = f).is_some(),
            "hybrid_spin_time" => v.parse::<u32>().ok().map(|n| tuning.hybrid_spin_time = n).is_some(),
            "fence_wait" => flag().map(|f| tuning.allow_wait_for_single_object_on_fence = f).is_some(),
            _ => false,
        };
        if !understood {
            refused.push(part.to_owned());
        }
    }
    (tuning, refused)
}

/// Gives the swap chain context `swap` the pacing's tuning, if it is not
/// the SDK's own; says once what it is.
fn tune_pacing(api: &Api, swap: *mut *mut c_void) {
    let mut tuning = pacing();
    let code = if tuning == ffi::PacingTuning::SDK {
        None
    } else {
        let mut set = ffi::KeyValue {
            header: ffi::Header::new(ffi::SWAPCHAIN_KEY_VALUE),
            key: ffi::KEY_FRAME_PACING_TUNING,
            value: 0,
            data: (&raw mut tuning).cast(),
        };
        // SAFETY: a configuration of the live swap chain context; the tuning
        // is read (copied) during the call.
        Some(unsafe { (api.configure)(swap, &mut set.header) })
    };
    if code.is_some_and(|c| c != ffi::OK) {
        tracing::warn!(?code, ?tuning, "FidelityFX frame generation: the swap chain refused the pacing's tuning (VICTORY_FRAMEGEN_PACING); its own defaults pace");
    } else if asked() || code.is_some() {
        once!(
            info,
            safety_margin_ms = tuning.safety_margin_ms,
            variance_factor = tuning.variance_factor,
            hybrid_spin = tuning.allow_hybrid_spin,
            hybrid_spin_time = tuning.hybrid_spin_time,
            fence_wait = tuning.allow_wait_for_single_object_on_fence,
            sdk_defaults = code.is_none(),
            "FidelityFX frame generation: the swap chain's pacing (VICTORY_FRAMEGEN_PACING)"
        );
    }
}

fn configuration(
    swap_chain: usize,
    context: *mut c_void,
    enabled: bool,
    frame: u64,
    rect: ffi::Rect,
) -> ffi::ConfigureFrameGeneration {
    ffi::ConfigureFrameGeneration {
        header: ffi::Header::new(ffi::CONFIGURE_FRAMEGENERATION),
        swap_chain: swap_chain as *mut c_void,
        present_callback: None,
        present_callback_context: null_mut(),
        generate: Some(generate),
        generate_context: context,
        enabled,
        allow_async: async_on(),
        hudless: Resource::EMPTY,
        flags: debug_flags(),
        only_generated: false,
        rect,
        frame,
    }
}

/// Whether a present of title frame `frame` gets a generated frame before it:
/// switched on, a context, and a prepare pass recorded for it (or, the title
/// recording ahead of what is shown, one since the last present).
fn generates(
    switched_on: bool,
    has_context: bool,
    prepared_for: u64,
    prepares: u64,
    frame: u64,
) -> bool {
    switched_on && has_context && (prepared_for == frame || prepares > 0)
}

/// The presented frame rate from the swap chain's statistics over
/// `seconds`, if they are plausible for `real` frames: at least as many,
/// at most four times as many.
fn presented_rate(before: u32, after: u32, real: u32, seconds: f64) -> Option<f64> {
    let shown = after.wrapping_sub(before);
    (seconds > 0.0 && real > 0 && shown >= real && shown <= real * 4)
        .then(|| f64::from(shown) / seconds)
}

/// The presenter's part: the overlay's texture and the rate meter.
pub(crate) struct Swap {
    ui: Option<(ID3D12Resource, (u32, u32), DXGI_FORMAT)>,
    /// The swap chain has a texture of ours to lay over the frames.
    registered: bool,
    since: Instant,
    real: u32,
    generated: u32,
    statistics: Option<u32>,
    rate: Option<crate::overlay::ui::Generation>,
    /// Generated frames given a HUD-less picture since the last rate, and of
    /// them those whose picture was the base display plane.
    with_hudless: u32,
    with_base_plane: u32,
    /// Where this present's HUD-less picture came from ([`Self::hudless`]).
    hudless_from: HudlessFrom,
    /// The HUD-less picture as FFX takes it: the swap chain's buffers' size
    /// and format, the title's picture where the presenter puts it. One, or
    /// two used in turn on async compute ([`async_on`]: FFX reads one while
    /// the next frame fills the other).
    hudless_full: [Option<(ID3D12Resource, (u32, u32), DXGI_FORMAT)>; 2],
    hudless_turn: usize,
    /// Since the frame generation line was last said: presents timed (with
    /// generation on), their time in `Present`, those of more than
    /// [`SLOW_PRESENT`] and the longest.
    timed: u32,
    presenting: Duration,
    slow_presents: u32,
    slowest: Duration,
}

/// A present that took longer than this held the presenting thread.
const SLOW_PRESENT: Duration = Duration::from_millis(2);

/// Milliseconds a frame of `total` nanoseconds over `frames`.
fn per_frame_ms(total: u64, frames: u32) -> f64 {
    total as f64 / 1e6 / f64::from(frames.max(1))
}

impl Swap {
    /// Makes the swap chain through FFX in place of `CreateSwapChainForHwnd`;
    /// `None` (said why) leaves it to the caller.
    pub(crate) fn create(
        factory: &IDXGIFactory2,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
        queue: &ID3D12CommandQueue,
    ) -> Option<(Swap, IDXGISwapChain3)> {
        let api = API.get()?;
        let mut desc = *desc;
        let attempt = |desc: &mut DXGI_SWAP_CHAIN_DESC1,
                       with_version: bool|
         -> Result<(Box<*mut c_void>, IDXGISwapChain4), u32> {
            let mut raw: *mut c_void = null_mut();
            let mut version = ffi::Version {
                header: ffi::Header::new(ffi::SWAPCHAIN_VERSION),
                version: ffi::SWAPCHAIN_DX12_VERSION,
            };
            let mut create = ffi::SwapChainForHwnd {
                header: ffi::Header::new(ffi::SWAPCHAIN_FOR_HWND),
                swap_chain: &mut raw,
                hwnd: hwnd.0,
                desc: (desc as *mut DXGI_SWAP_CHAIN_DESC1).cast(),
                fullscreen: null_mut(),
                factory: factory.as_raw(),
                queue: queue.as_raw(),
            };
            if with_version {
                create.header.next = &raw mut version.header;
            }
            let mut handle = Box::new(null_mut::<c_void>());
            // SAFETY: a creation chain of live descriptions; the swap chain
            // comes back with a reference that becomes ours.
            let code = unsafe { (api.create)(&mut *handle, &mut create.header, null()) };
            if code != ffi::OK || raw.is_null() {
                return Err(code);
            }
            // SAFETY: the DLL's IDXGISwapChain4, with its reference.
            Ok((handle, unsafe { IDXGISwapChain4::from_raw(raw) }))
        };
        let made = attempt(&mut desc, true).or_else(|code| {
            tracing::info!(code, "FidelityFX: the frame generation swap chain refused its version description; asked again without");
            attempt(&mut desc, false)
        });
        let (mut handle, swap_chain) = match made {
            Ok(made) => made,
            Err(code) => {
                tracing::warn!(
                    code,
                    "FidelityFX did not make its frame generation swap chain: an ordinary one, upscaling only"
                );
                set_status(Status::Failed(format!(
                    "the swap chain was refused (code {code})"
                )));
                return None;
            }
        };
        let swap_chain = match swap_chain.cast::<IDXGISwapChain3>() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "FidelityFX's swap chain is not a swap chain 3: an ordinary one, upscaling only");
                set_status(Status::Failed(e.to_string()));
                return None;
            }
        };
        tune_pacing(api, &mut *handle);
        *state() = Some(State {
            swap: Some(handle),
            display: Some(Display {
                swap_chain: swap_chain.as_raw() as usize,
                size: (desc.Width, desc.Height),
                format: desc.Format,
            }),
            ..State::default()
        });
        set_status(Status::Ready);
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            "FidelityFX: presenting through the frame generation swap chain (generation switches live: VICTORY_FSR_FRAMEGEN, the menu's Game settings)"
        );
        let now = Instant::now();
        Some((
            Swap {
                ui: None,
                registered: false,
                since: now,
                real: 0,
                generated: 0,
                statistics: None,
                rate: None,
                with_hudless: 0,
                with_base_plane: 0,
                hudless_from: HudlessFrom::None,
                hudless_full: [None, None],
                hudless_turn: 0,
                timed: 0,
                presenting: Duration::ZERO,
                slow_presents: 0,
                slowest: Duration::ZERO,
            },
            swap_chain,
        ))
    }

    /// Before the swap chain's buffers are made again: generation off, the
    /// swap chain's presents done, the context retired (title lists may
    /// still hold its prepare passes).
    pub(crate) fn resizing(&mut self) {
        // (The swap chain lets go of the overlay's texture before it goes.)
        self.no_overlay();
        if let Some(api) = API.get()
            && let Some(state) = state().as_mut()
        {
            if let Some(display) = state.display.take()
                && let Some(mut g) = state.current.take()
            {
                quiet(api, display.swap_chain, &mut g);
                state.retired.push((g, crate::queue::title_presents()));
            }
            wait_for_presents(api, state);
        }
        self.ui = None;
    }

    /// The buffers were made again.
    pub(crate) fn resized(
        &mut self,
        swap_chain: &IDXGISwapChain3,
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) {
        if let Some(state) = state().as_mut() {
            state.display = Some(Display {
                swap_chain: swap_chain.as_raw() as usize,
                size,
                format,
            });
            state.refused = None;
        }
    }

    /// The state the overlay's texture is kept in between frames (and given
    /// to FFX in).
    pub(crate) const OVERLAY_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATES(
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0
            | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0,
    );

    /// Has the overlay drawn (`draw`, if `showing`) into a texture of its
    /// own, cleared, in [`Self::OVERLAY_STATE`], and gives it to the swap
    /// chain to lay over every presented frame; nothing drawn, none.
    pub(crate) fn overlay(
        &mut self,
        device: &ID3D12Device,
        size: (u32, u32),
        format: DXGI_FORMAT,
        showing: bool,
        draw: impl FnOnce(&ID3D12Resource) -> bool,
    ) {
        let texture = if showing {
            self.ui_texture(device, size, format)
        } else {
            None
        };
        let drawn = texture.as_ref().is_some_and(draw);
        let ui = match (&texture, surface_format(format)) {
            (Some(t), Some(ffx_format)) if drawn => Resource {
                resource: t.as_raw(),
                description: [
                    ffi::TEXTURE_2D,
                    ffx_format,
                    size.0,
                    size.1,
                    1,
                    1,
                    0,
                    ffi::USAGE_RENDER_TARGET,
                ],
                state: ffi::STATE_PIXEL_COMPUTE_READ,
            },
            _ => Resource::EMPTY,
        };
        if !ui.resource.is_null() || self.registered {
            self.register(ui);
        }
    }

    /// The overlay is drawn on the buffer itself this frame (no frame is
    /// generated before it): the swap chain lays nothing over it.
    pub(crate) fn no_overlay(&mut self) {
        if self.registered {
            self.register(Resource::EMPTY);
        }
    }

    fn register(&mut self, ui: Resource) {
        self.registered = !ui.resource.is_null();
        let Some(api) = API.get() else { return };
        let mut guard = state();
        let Some(swap) = guard.as_mut().and_then(|s| s.swap.as_mut()) else {
            return;
        };
        let mut register = ffi::RegisterUi {
            header: ffi::Header::new(ffi::SWAPCHAIN_REGISTER_UI),
            ui,
            flags: ffi::UI_PREMULTIPLIED | ffi::UI_DOUBLE_BUFFERED,
        };
        // SAFETY: a configuration of the live swap chain context; the
        // texture is ours and the swap chain copies it at the present.
        let code = unsafe { (api.configure)(&mut **swap, &mut register.header) };
        if code != ffi::OK {
            once!(
                warn,
                code,
                "FidelityFX: the overlay's texture was refused; the HUD and menu may not show with frame generation"
            );
        }
    }

    fn ui_texture(
        &mut self,
        device: &ID3D12Device,
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) -> Option<ID3D12Resource> {
        if let Some((t, s, f)) = &self.ui
            && *s == size
            && *f == format
        {
            return Some(t.clone());
        }
        self.ui = None;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size.0),
            Height: size.1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a render target.
        let made = unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                Self::OVERLAY_STATE,
                None,
                &mut texture,
            )
        };
        if let Err(e) = made {
            once!(warn, error = %e, "FidelityFX: no texture for the overlay; it is not shown with frame generation");
            return None;
        }
        let texture = texture?;
        self.ui = Some((texture.clone(), size, format));
        Some(texture)
    }

    /// Configures the present of title frame `frame`, whose picture is
    /// `rect` of the buffer, with the HUD-less picture `hudless` (or
    /// none: [`Self::hudless`]); retired contexts whose lists have run go
    /// first (`settle`: waits for the card). Whether a frame is generated
    /// before it.
    pub(crate) fn before_present(
        &mut self,
        frame: u64,
        rect: (u32, u32, u32, u32),
        hudless: Resource,
        settle: impl FnOnce(),
    ) -> bool {
        let Some(api) = API.get() else { return false };
        let _spent = crate::live::FRAMEGEN.get().then(|| Spent::start(CONFIGURING));
        let due = |state: &State| state.retired.iter().any(|(_, at)| frame >= at + 8);
        if state().as_ref().is_some_and(due) {
            // (Not under the lock: the title's threads take it to prepare.)
            settle();
        }
        let mut guard = state();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        let Some(display) = state.display else {
            return false;
        };
        if due(state) {
            let (mut gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.retired)
                .into_iter()
                .partition(|(_, at)| frame >= at + 8);
            state.retired = kept;
            for (g, _) in &mut gone {
                quiet(api, display.swap_chain, g);
            }
            wait_for_presents(api, state);
            for (mut g, _) in gone {
                // SAFETY: a context of ours that nothing records with or
                // calls back into any more.
                let code = serialized(|| unsafe { (api.destroy)(g.slot(), null()) });
                tracing::info!(
                    code,
                    "FidelityFX: a frame generation context made for another size was let go"
                );
            }
        }
        let prepares = PREPARES.swap(0, Relaxed);
        let switched_on = crate::live::FRAMEGEN.get();
        let on = generates(
            switched_on,
            state.current.is_some(),
            if prepares > 0 { frame } else { u64::MAX },
            prepares,
            frame,
        );
        // The number of the pass that was submitted for this present.
        let id = PREPARED_FOR.load(Relaxed);
        if on && !state.was_on {
            // History from before the pause is stale.
            RESET.store(true, Relaxed);
        }
        state.was_on = on;
        let Some(g) = state.current.as_mut() else {
            return false;
        };
        let context = (&mut *g.handle as *mut *mut c_void).cast::<c_void>();
        let rect = ffi::Rect {
            left: rect.0 as i32,
            top: rect.1 as i32,
            width: rect.2 as i32,
            height: rect.3 as i32,
        };
        let mut c = configuration(display.swap_chain, context, on, id, rect);
        if on {
            c.hudless = hudless;
            self.with_hudless += u32::from(!hudless.resource.is_null());
            self.with_base_plane += u32::from(!hudless.resource.is_null() && self.hudless_from == HudlessFrom::BasePlane);
        }
        // SAFETY: a configuration of a live context; the callback's context
        // is its handle slot, which lives as long as it.
        let code = serialized(|| unsafe { (api.configure)(g.slot(), &mut c.header) });
        if code != ffi::OK {
            once!(
                warn,
                code,
                "FidelityFX refused the frame generation configuration; frames are not generated"
            );
            return false;
        }
        on
    }

    /// After the present: counts it (and, generating, the frame before it)
    /// and every second reads how many the swap chain presented.
    /// `presented_in`: how long its `Present` took (timed with generation
    /// on, [`timing`]).
    pub(crate) fn after_present(
        &mut self,
        swap_chain: &IDXGISwapChain3,
        generated: bool,
        presented_in: Option<Duration>,
    ) {
        self.real += 1;
        self.generated += u32::from(generated);
        // (The shown census, VICTORY_SHOWN_INTERVALS=1, counts the frames
        // asked for beside the pictures the screen got.)
        crate::shown::generated_asked(generated);
        if let Some(took) = presented_in {
            self.timed += 1;
            self.presenting += took;
            self.slow_presents += u32::from(took > SLOW_PRESENT);
            self.slowest = self.slowest.max(took);
        }
        let seconds = self.since.elapsed().as_secs_f64();
        if seconds < 1.0 {
            return;
        }
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: a plain query of our swap chain.
        let count = unsafe { swap_chain.GetFrameStatistics(&mut stats) }
            .ok()
            .map(|()| stats.PresentCount);
        let measured = match (self.statistics, count) {
            (Some(before), Some(after)) => presented_rate(before, after, self.real, seconds),
            _ => None,
        };
        let real_fps = f64::from(self.real) / seconds;
        let share = f64::from(self.generated) / f64::from(self.real.max(1));
        let hudless = f64::from(self.with_hudless) / f64::from(self.generated.max(1));
        static LINES: AtomicU64 = AtomicU64::new(0);
        if self.generated > 0 && LINES.fetch_add(1, Relaxed).is_multiple_of(10) {
            // (The time of the calls is per real frame since the line was
            // last said: the prepare passes on the title's threads, the rest
            // on the presenting thread, the generation inside `Present`.)
            let spent: [u64; 5] = std::array::from_fn(|i| SPENT[i].swap(0, Relaxed));
            let frames = self.timed;
            let ms = |i: usize| per_frame_ms(spent[i], frames);
            // (Counted only with the title's camera on.)
            let [title, held, fixed, cuts, refused, fov_off] = camera::take_counts();
            let pose_part = if PREPARE_V2.load(Relaxed) && camera::on() {
                format!(
                    "; camera: {title} from the title, {held} held, {fixed} fixed, {cuts} cuts, {refused} velocity passes refused, {fov_off} with another field of view"
                )
            } else {
                "; camera: fixed (VICTORY_FRAMEGEN_CAMERA=0 or no camera vectors)".to_owned()
            };
            tracing::info!(
                "FidelityFX frame generation: {} of {} frames generated, {} of them with the HUD-less picture ({} from the base display plane, VICTORY_FSR_FG_HUDLESS); async compute {}; per real frame over the last {} (ms): prepare {:.3}, configure {:.3}, HUD-less copy {:.3}, present {:.3} (generation {:.3}, of it waiting for its lock {:.3}), {} presents over 2 ms (longest {:.1} ms){}",
                self.generated,
                self.real,
                self.with_hudless,
                self.with_base_plane,
                if async_on() { "on" } else { "off" },
                frames,
                ms(PREPARING),
                ms(CONFIGURING),
                ms(HUDLESS_COPY),
                self.presenting.as_secs_f64() * 1e3 / f64::from(frames.max(1)),
                ms(GENERATING),
                ms(GENERATION_LOCK),
                self.slow_presents,
                self.slowest.as_secs_f64() * 1e3,
                pose_part
            );
            (self.timed, self.presenting, self.slow_presents, self.slowest) = (0, Duration::ZERO, 0, Duration::ZERO);
        }
        self.rate = (self.generated > 0 || crate::live::FRAMEGEN.get()).then(|| {
            crate::overlay::ui::Generation {
                presented_fps: measured.unwrap_or(real_fps * (1.0 + share)),
                real_fps,
                measured: measured.is_some(),
                share,
                hudless,
            }
        });
        (self.since, self.real, self.generated, self.statistics) = (Instant::now(), 0, 0, count);
        (self.with_hudless, self.with_base_plane) = (0, 0);
    }

    /// This present's HUD-less picture: the copy taken on the title's list
    /// before its UI composite ([`capture_hudless`]), if one was taken since
    /// the last present and is of the picture's size, put where the picture
    /// goes in the buffer (`at`, borderless; black around it as on the
    /// buffer); else, with `VICTORY_FSR_FG_HUDLESS=1` ([`base_plane_on`]),
    /// the base display plane `base` (in its state, given when the presenter
    /// composed the title's two planes: the interface is on the other plane,
    /// so the base plane is the picture without it). Recorded on the
    /// presenter's `list`, which runs after the title's lists and before the
    /// present; none (empty) otherwise.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hudless(
        &mut self,
        host: &crate::host::Host,
        list: &crate::host::HostList,
        picture: (u32, u32),
        at: Option<(u32, u32)>,
        buffer: (u32, u32),
        format: DXGI_FORMAT,
        base: Option<(&ID3D12Resource, D3D12_RESOURCE_STATES)>,
    ) -> Resource {
        self.hudless_from = HudlessFrom::None;
        let captured = CAPTURES.swap(0, Relaxed) > 0;
        if !hudless_on() {
            return Resource::EMPTY;
        }
        let Some(ffx_format) = surface_format(format) else {
            return Resource::EMPTY;
        };
        // (Without a place in the buffer the picture is the buffer.)
        let title = captured
            .then(|| HUDLESS.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .flatten()
            .filter(|(_, size, _)| *size == picture && (at.is_some() || picture == buffer));
        let (source, held, from) = match (title, base) {
            (Some((title, ..)), _) => (title, D3D12_RESOURCE_STATE_COMMON, HudlessFrom::Capture),
            (None, Some((plane, state))) if base_plane_on() && at.is_none() && base_plane_fits(plane, buffer, format) => {
                (plane.clone(), state, HudlessFrom::BasePlane)
            }
            _ => return Resource::EMPTY,
        };
        let _spent = Spent::start(HUDLESS_COPY);
        // On async compute two copies in turn, read by compute only; else
        // one, as before.
        let asynchronous = async_on();
        let read = if asynchronous { Self::HUDLESS_ASYNC_STATE } else { Self::OVERLAY_STATE };
        if asynchronous {
            self.hudless_turn ^= 1;
        }
        let slot = &mut self.hudless_full[self.hudless_turn];
        if slot.as_ref().is_none_or(|(_, s, f)| (*s, *f) != (buffer, format)) {
            *slot = texture(&host.device, buffer, format, read, true).map(|t| (t, buffer, format));
        }
        let Some((full, ..)) = &*slot else {
            return Resource::EMPTY;
        };
        list.keep(&source);
        list.keep(full);
        let l = &list.list;
        let to_source = held != D3D12_RESOURCE_STATE_COPY_SOURCE;
        // SAFETY: an open list; our two textures, the title's copy kept in
        // the common state between uses (the base plane in `held`, its state
        // after the composite) and ours in `read`.
        unsafe {
            if to_source {
                l.ResourceBarrier(&[crate::host::transition(&source, held, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            match (at, from) {
                (Some((x, y)), _) => {
                    // Black around the picture, as the buffer has it.
                    l.ResourceBarrier(&[crate::host::transition(
                        full,
                        read,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                    )]);
                    l.ClearRenderTargetView(
                        host.rtv(Some(full), None),
                        &[0.0, 0.0, 0.0, 1.0],
                        None,
                    );
                    l.ResourceBarrier(&[crate::host::transition(
                        full,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(full),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&source),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    l.CopyTextureRegion(&to, x, y, 0, &from, None);
                }
                (None, HudlessFrom::BasePlane) => {
                    // (Its first level only: the plane may have more.)
                    l.ResourceBarrier(&[crate::host::transition(
                        full,
                        read,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(full),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&source),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                }
                (None, _) => {
                    l.ResourceBarrier(&[crate::host::transition(
                        full,
                        read,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    l.CopyResource(full, &source);
                }
            }
            l.ResourceBarrier(&[crate::host::transition(full, D3D12_RESOURCE_STATE_COPY_DEST, read)]);
            if to_source {
                l.ResourceBarrier(&[crate::host::transition(&source, D3D12_RESOURCE_STATE_COPY_SOURCE, held)]);
            }
        }
        self.hudless_from = from;
        match from {
            HudlessFrom::BasePlane => {
                once!(info, picture = ?picture, buffer = ?buffer, "FidelityFX frame generation: the HUD-less picture is the base display plane (the title's interface is on the overlay plane; VICTORY_FSR_FG_HUDLESS=1)");
            }
            _ => {
                once!(info, picture = ?picture, buffer = ?buffer, "FidelityFX frame generation: the HUD-less picture (taken before the title's UI composite) goes with the generated frames; the title's UI is kept out of interpolation");
            }
        }
        Resource {
            resource: full.as_raw(),
            description: [ffi::TEXTURE_2D, ffx_format, buffer.0, buffer.1, 1, 1, 0, 0],
            state: if asynchronous { ffi::STATE_COMPUTE_READ } else { ffi::STATE_PIXEL_COMPUTE_READ },
        }
    }

    /// The HUD-less picture's state between uses on async compute: compute
    /// reads only. FFX moves it on a compute list there, where a state with
    /// pixel-shader reads in it is an invalid call (upstream #87: the device
    /// went at the first async present).
    const HUDLESS_ASYNC_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

    /// The rates for the overlay.
    pub(crate) fn rate(&self) -> Option<crate::overlay::ui::Generation> {
        self.rate
    }
}

/// The HUD-less picture (`VICTORY_FRAMEGEN_HUDLESS`, on unless `0`; only
/// with frame generation asked for): the title's picture as it is right
/// before its UI composite, given to FFX with each generated frame so that
/// the UI's pixels are kept out of interpolation.
///
/// The title draws its HUD (Scaleform) into a target of its own, cleared
/// each frame, then lays it over the finished picture with one triangle over
/// the screen of the programs `sga_dr_vs_pos_color_tex` and `default_ps_tex`
/// into the picture it presents (capture-1, lists 332-337: the TAA2 spatial
/// upscale writes #66, the UI goes into #3947, `337:14` composites #3947
/// over #66). Before the first such draw of a frame whose target is the
/// presented picture's size and format, the target is copied on the title's
/// list ([`capture_hudless`]); the presenter puts the copy where the picture
/// goes in the buffer ([`Swap::hudless`]). A frame without it (menus,
/// another composite) has none, as before.
pub(crate) fn hudless_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let possible = asked() || API.get().is_some();
        let on = possible && hudless_switch(std::env::var("VICTORY_FRAMEGEN_HUDLESS").ok().as_deref());
        if possible {
            tracing::info!(on, "FidelityFX frame generation: the HUD-less picture before the title's UI composite (VICTORY_FRAMEGEN_HUDLESS)");
        }
        on
    })
}

fn hudless_switch(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// Where a present's HUD-less picture came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HudlessFrom {
    None,
    /// The copy before the title's UI composite ([`capture_hudless`]).
    Capture,
    /// The base display plane, the presenter composing two.
    BasePlane,
}

/// The base display plane as the HUD-less picture where no copy before the
/// UI composite was taken and the presenter composed the title's two planes
/// (`VICTORY_FSR_FG_HUDLESS=1`; off by default; with the HUD-less picture on,
/// [`hudless_on`]). With a 2560x1440 output the title runs Series S's legacy
/// interface (`fsr_4k`'s `output_1440p`) and presents its interface on a
/// plane of its own ("display output: compositing two planes (overlay
/// active)"); it draws no UI composite into the picture, so no copy was ever
/// taken there ("0 of them with the HUD-less picture" in every 1440p run).
/// The base plane is then the picture without the interface (upstream #11
/// and #35 found it so on Series S; gamingwithhomie 0739949 leaves two-plane
/// presents out). Read once.
fn base_plane_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_FSR_FG_HUDLESS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("FidelityFX frame generation: with two display planes the base plane is the HUD-less picture (VICTORY_FSR_FG_HUDLESS=1)");
        }
        on
    })
}

/// Whether the base plane can be copied into a HUD-less picture of `buffer`
/// and `format`: a 2D texture of one sample, its first level the buffer's
/// size, in a format the swap chain's copies alike.
fn base_plane_fits(plane: &ID3D12Resource, buffer: (u32, u32), format: DXGI_FORMAT) -> bool {
    // SAFETY: a plain query of a live texture.
    let desc = unsafe { plane.GetDesc() };
    let fits = plane_fits(&desc, buffer, format);
    if !fits {
        once!(
            info,
            size = ?(desc.Width, desc.Height),
            format = desc.Format.0,
            buffer = ?buffer,
            buffer_format = format.0,
            "FidelityFX frame generation: the base display plane is not of the swap chain's size or format family; no HUD-less picture from it"
        );
    }
    fits
}

fn plane_fits(desc: &D3D12_RESOURCE_DESC, buffer: (u32, u32), format: DXGI_FORMAT) -> bool {
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.SampleDesc.Count == 1
        && (desc.Width, desc.Height) == (u64::from(buffer.0), buffer.1)
        && family(desc.Format.0).is_some()
        && family(desc.Format.0) == family(format.0)
}

/// A program of the title's UI composite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiPart {
    Vertex,
    Pixel,
}

/// The UI composite's programs, by the names in their containers.
const UI_COMPOSITE: [(&str, &[u8], UiPart); 2] = [
    ("vertex", b"sga_dr_vs_pos_color_tex", UiPart::Vertex),
    ("pixel", b"default_ps_tex", UiPart::Pixel),
];

fn ui_part_of(stage: &str, container: &[u8]) -> Option<UiPart> {
    UI_COMPOSITE
        .iter()
        .find(|(s, name, _)| *s == stage && container.windows(name.len()).any(|w| w == *name))
        .map(|(.., part)| *part)
}

/// Its part in the title's UI composite, for a shader of `stage` (none
/// without the HUD-less picture).
pub(crate) fn ui_part(stage: &str, container: &[u8]) -> Option<UiPart> {
    hudless_on().then(|| ui_part_of(stage, container)).flatten()
}

/// The title's presented picture: width and height, and format (from the
/// presenter, each present).
static PICTURE: AtomicU64 = AtomicU64::new(0);
static PICTURE_FORMAT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub(crate) fn presented_picture(size: (u32, u32), format: DXGI_FORMAT) {
    PICTURE.store((u64::from(size.0) << 32) | u64::from(size.1), Relaxed);
    PICTURE_FORMAT.store(format.0, Relaxed);
}

/// Formats one swap chain format is copied from (as the presenter's).
fn family(format: i32) -> Option<u8> {
    Some(match format {
        27..=32 => 1,
        87 | 90 | 91 => 2,
        23..=25 => 3,
        9..=14 => 4,
        _ => return None,
    })
}

/// Whether a target of `size` and `format` is the presented picture's.
fn is_picture(size: (u32, u32), format: i32, picture: u64, picture_format: i32) -> bool {
    let (w, h) = ((picture >> 32) as u32, picture as u32);
    w != 0 && size == (w, h) && family(format).is_some() && family(format) == family(picture_format)
}

/// The title's copy of the HUD-less picture (kept in the common state
/// between uses), its size and format.
static HUDLESS: Mutex<Option<(ID3D12Resource, (u32, u32), DXGI_FORMAT)>> = Mutex::new(None);
/// Lists with a copy submitted since the last present ([`submitted_hudless`]).
static CAPTURES: AtomicU64 = AtomicU64::new(0);

/// A list that copies the HUD-less picture is being submitted. Lists are
/// translated on several threads ahead of the presents before them: which
/// frame a copy is of is known only here, on the thread that presents too.
/// (Counted as it was recorded, the next frame's copy was taken for this
/// one's, or left out as a second one, and the UI was interpolated.)
pub(crate) fn submitted_hudless() {
    CAPTURES.fetch_add(1, Relaxed);
}

/// Before the title's UI composite on `list`, whose first target is
/// `resource` (host texture `texture`, in the render target state): copies
/// it, once a frame, if it is the presented picture and frames are being
/// generated. On the same queue as the presenter, so the copy runs before
/// that frame's present and after the one before.
pub(crate) fn capture_hudless(
    list: &crate::host::HostList,
    resource: crate::object::This,
    texture: &ID3D12Resource,
) {
    if !crate::live::FRAMEGEN.get() || status() != Status::Ready {
        return;
    }
    // SAFETY: a plain query of a live texture.
    let desc = unsafe { texture.GetDesc() };
    let size = (desc.Width as u32, desc.Height);
    // (A copy of the whole texture: one level, one layer, one sample, as ours.)
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.MipLevels == 1
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1;
    if !plain
        || !is_picture(
            size,
            desc.Format.0,
            PICTURE.load(Relaxed),
            PICTURE_FORMAT.load(Relaxed),
        )
    {
        once!(
            info,
            ?size,
            format = desc.Format.0,
            "FidelityFX frame generation: a UI composite into another target than the presented picture; no HUD-less picture from it"
        );
        return;
    }
    // (The first of a list: the title has one composite a frame.)
    const HUDLESS_COPY: usize = usize::MAX - 0x4a;
    if !list.first_use(HUDLESS_COPY) {
        return;
    }
    let frame = crate::queue::title_presents() + 1;
    let mut kept = HUDLESS.lock().unwrap_or_else(|e| e.into_inner());
    if kept
        .as_ref()
        .is_none_or(|(_, s, f)| (*s, *f) != (size, desc.Format))
    {
        *kept = texture_made(size, desc.Format);
    }
    let Some((copy, ..)) = kept.as_ref() else {
        return;
    };
    const RENDER_TARGET: u32 = 0x4;
    const COPY_SOURCE: u32 = 0x800;
    crate::list::ensure_state(list, resource, COPY_SOURCE);
    list.keep(copy);
    // SAFETY: an open list (its held barriers go first, by its `Deref`); the
    // title's target is in the copy state, ours common between uses.
    unsafe {
        let l = &list.list;
        l.ResourceBarrier(&[crate::host::transition(
            copy,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        l.CopyResource(copy, texture);
        l.ResourceBarrier(&[crate::host::transition(
            copy,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
        )]);
    }
    crate::list::ensure_state(list, resource, RENDER_TARGET);
    list.copies_hudless();
    once!(
        info,
        ?size,
        format = desc.Format.0,
        frame,
        "FidelityFX frame generation: the picture is copied before the title's UI composite (HUD-less)"
    );
}

fn texture_made(
    size: (u32, u32),
    format: DXGI_FORMAT,
) -> Option<(ID3D12Resource, (u32, u32), DXGI_FORMAT)> {
    let device = &crate::host::host()?.device;
    texture(device, size, format, D3D12_RESOURCE_STATE_COMMON, false).map(|t| (t, size, format))
}

/// A texture of ours, in `state`; a render target if `target`.
fn texture(
    device: &ID3D12Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    state: D3D12_RESOURCE_STATES,
    target: bool,
) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size.0),
        Height: size.1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Flags: if target {
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
        } else {
            D3D12_RESOURCE_FLAG_NONE
        },
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a texture.
    match unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made)
    } {
        Ok(()) => made,
        Err(e) => {
            once!(warn, error = %e, ?size, format = format.0, "FidelityFX frame generation: no texture for the HUD-less picture; frames go without it");
            None
        }
    }
}

fn wait_for_presents(api: &Api, state: &mut State) {
    if let Some(swap) = state.swap.as_mut() {
        let mut wait = ffi::Header::new(ffi::SWAPCHAIN_WAIT_FOR_PRESENTS);
        // SAFETY: a dispatch on the live swap chain context.
        let _ = unsafe { (api.dispatch)(&mut **swap, &mut wait) };
    }
}

/// A line for the menu: what frame generation is this run.
pub(crate) fn status_line() -> (String, bool) {
    match status() {
        Status::Off => ("Not started with it: applies on restart.".to_owned(), false),
        Status::NoUpscaler => (
            "Needs the PC FSR upscaler (-Fsr3 / -Fsr4K): applies on restart with it.".to_owned(),
            false,
        ),
        Status::Missing(path) => (
            format!(
                "{} is missing ({}): copy it from {SOURCE}; applies on restart.",
                DLL,
                path.display()
            ),
            false,
        ),
        Status::Failed(why) => (
            format!("Could not be used: {why}. Upscaling only; see the log."),
            false,
        ),
        Status::Loaded => ("Loaded; waiting for the swap chain.".to_owned(), false),
        Status::Ready => (
            "Switches at the next frame (FFX's swap chain is in place).".to_owned(),
            true,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_comes_from_the_variable_then_the_menu() {
        assert!(!parse_asked(None, None));
        assert!(parse_asked(Some("1"), None));
        assert!(!parse_asked(Some("0"), Some("1")));
        assert!(parse_asked(Some(" 1 "), Some("0")));
        assert!(parse_asked(None, Some("1")));
        assert!(!parse_asked(Some(""), Some("0")));
        assert!(parse_asked(Some(""), Some("1")));
        assert!(!parse_asked(None, Some("yes")));
    }

    #[test]
    fn the_newest_fsr_3_1_frame_generation_is_asked_for() {
        let offered = |names: &[&str]| -> Vec<(u64, String)> {
            names
                .iter()
                .zip(1..)
                .map(|(n, id)| (id, n.to_string()))
                .collect()
        };
        assert_eq!(choose(&offered(&["4.0.2", "3.1.6", "3.1.5"])), Some(1));
        assert_eq!(choose(&offered(&["FSR 3.1.10", "3.1.9"])), Some(0));
        assert_eq!(choose(&offered(&["4.0.2", "3.10.0"])), None);
        assert_eq!(choose(&[]), None);
        assert_eq!(fsr_3_1_patch("v3.1.6"), Some(6));
    }

    #[test]
    fn flags_follow_the_upscaler_and_the_format() {
        // The title's: HDR colour, inverted depth, auto exposure; and with
        // motion vectors at display resolution.
        assert_eq!(
            create_flags(0x29, DXGI_FORMAT_R8G8B8A8_UNORM),
            ffi::DEPTH_INVERTED
        );
        assert_eq!(
            create_flags(0x2b, DXGI_FORMAT_R10G10B10A2_UNORM),
            ffi::DEPTH_INVERTED | ffi::DISPLAY_RESOLUTION_MOTION_VECTORS
        );
        assert_eq!(
            create_flags(0x14, DXGI_FORMAT_R16G16B16A16_FLOAT),
            ffi::DEPTH_INFINITE | ffi::MOTION_VECTORS_JITTER_CANCELLATION | ffi::HIGH_DYNAMIC_RANGE
        );
        assert_eq!(surface_format(DXGI_FORMAT_R8G8B8A8_UNORM), Some(10));
        assert_eq!(surface_format(DXGI_FORMAT_B8G8R8A8_UNORM), Some(14));
        assert_eq!(surface_format(DXGI_FORMAT_R10G10B10A2_UNORM), Some(17));
        assert_eq!(surface_format(DXGI_FORMAT_R16G16B16A16_FLOAT), Some(4));
        assert_eq!(surface_format(DXGI_FORMAT_R32_FLOAT), None);
    }

    /// Calls on a context never overlap across threads (the prepare beside
    /// the generation crashed in the DLL), and one made from inside another
    /// on the same thread does not wait for itself.
    #[test]
    fn calls_on_a_context_take_turns() {
        use std::sync::atomic::AtomicU32;
        static INSIDE: AtomicU32 = AtomicU32::new(0);
        static MOST: AtomicU32 = AtomicU32::new(0);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..200 {
                        serialized(|| {
                            let now = INSIDE.fetch_add(1, Relaxed) + 1;
                            MOST.fetch_max(now, Relaxed);
                            // FFX calling back from inside: no deadlock.
                            serialized(std::hint::spin_loop);
                            INSIDE.fetch_sub(1, Relaxed);
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(MOST.load(Relaxed), 1);
    }

    /// The UI composite's two programs are found by their names (capture-1,
    /// `337:14`), each in its own stage; their kin are not.
    #[test]
    fn the_ui_composite_is_found_by_its_programs() {
        let container = |name: &str| {
            [
                b"DXBC....".as_slice(),
                name.as_bytes(),
                b"\0RDAT".as_slice(),
            ]
            .concat()
        };
        assert_eq!(
            ui_part_of("vertex", &container("sga_dr_vs_pos_color_tex")),
            Some(UiPart::Vertex)
        );
        assert_eq!(
            ui_part_of("pixel", &container("default_ps_tex")),
            Some(UiPart::Pixel)
        );
        assert_eq!(ui_part_of("vertex", &container("sga_dr_vs_pos")), None);
        assert_eq!(ui_part_of("pixel", &container("sga_dr_ps")), None);
        assert_eq!(
            ui_part_of("pixel", &container("sga_dr_vs_pos_color_tex")),
            None
        );
        assert_eq!(ui_part_of("compute", &container("default_ps_tex")), None);
        assert!(hudless_switch(None) && hudless_switch(Some("1")) && !hudless_switch(Some(" 0")));
    }

    /// The copy is taken only of a target that is the presented picture:
    /// its size, and a format the presenter copies alike.
    #[test]
    fn only_the_presented_picture_is_taken() {
        let picture = (3840u64 << 32) | 2160;
        assert!(is_picture((3840, 2160), 28, picture, 28));
        assert!(is_picture((3840, 2160), 29, picture, 28)); // its sRGB view's format
        assert!(!is_picture((3840, 2160), 87, picture, 28));
        assert!(!is_picture((2560, 1440), 28, picture, 28)); // the UI's own target at another size
        assert!(!is_picture((3840, 2160), 28, 0, 28)); // nothing presented yet
        assert!(!is_picture((3840, 2160), 41, picture, 41));
    }

    /// Async compute only when asked, by our name or upstream's.
    #[test]
    fn async_compute_is_asked_by_either_name() {
        assert!(!async_switch(None, None));
        assert!(async_switch(Some("1"), None));
        assert!(async_switch(None, Some(" 1")));
        assert!(!async_switch(Some("0"), Some("yes")));
        assert_eq!(ffi::ASYNC_WORKLOAD_SUPPORT & create_flags(0x2f, DXGI_FORMAT_R16G16B16A16_FLOAT), 0);
    }

    /// Upstream #101's test: the smoothed frame time starts at the sample,
    /// moves a quarter of the way, bounded to 0.5 to 1.75 times.
    #[test]
    fn the_smoothed_frame_time_starts_at_the_sample_and_moves_by_quarters() {
        let mut ema = 0.0;
        assert_eq!(ema_step(16.7, Some(16.7), false, &mut ema), 16.7);
        let up = ema_step(100.0, None, false, &mut ema);
        assert!((up - (16.7 + 0.25 * (16.7 * 1.75 - 16.7))).abs() < 1e-3, "{up}");
        let before = ema;
        let down = ema_step(1.0, None, false, &mut ema);
        assert!((down - (before + 0.25 * (before * 0.5 - before))).abs() < 1e-3, "{down}");
        assert_eq!(ema_step(33.3, None, true, &mut ema), 33.3);
        assert_eq!(ema_step(16.0, Some(9000.0), true, &mut ema), 16.0);
        assert_eq!(ema_step(300.0, None, true, &mut ema), 200.0);
        assert_eq!(ema_step(1.0, None, true, &mut ema), 4.0);
        // The title's lumpy pairs (52 and 17 ms) settle near their mean.
        let mut ema = 0.0;
        for i in 0..200 {
            ema_step(if i % 2 == 0 { 52.0 } else { 17.0 }, None, false, &mut ema);
        }
        assert!((25.0..45.0).contains(&ema), "{ema}");
    }

    /// The base plane is taken only at the buffer's size, one sample, in
    /// the swap chain's format family (its typeless and sRGB kin too).
    #[test]
    fn the_base_plane_is_taken_only_where_it_fits() {
        let desc = |w: u64, h: u32, format: i32, samples: u32| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: w,
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT(format),
            SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
            ..Default::default()
        };
        let buffer = (2560, 1440);
        assert!(plane_fits(&desc(2560, 1440, 28, 1), buffer, DXGI_FORMAT_R8G8B8A8_UNORM));
        assert!(plane_fits(&desc(2560, 1440, 27, 1), buffer, DXGI_FORMAT_R8G8B8A8_UNORM));
        assert!(!plane_fits(&desc(1920, 1080, 28, 1), buffer, DXGI_FORMAT_R8G8B8A8_UNORM));
        assert!(!plane_fits(&desc(2560, 1440, 24, 1), buffer, DXGI_FORMAT_R8G8B8A8_UNORM));
        assert!(!plane_fits(&desc(2560, 1440, 28, 4), buffer, DXGI_FORMAT_R8G8B8A8_UNORM));
    }

    #[test]
    fn a_frame_is_generated_only_after_a_prepare() {
        assert!(generates(true, true, 41, 1, 41));
        // Recorded ahead: counted at the present before, its own present
        // finds its number.
        assert!(generates(true, true, 42, 0, 42));
        assert!(generates(true, true, 40, 1, 41)); // one since the last present
        assert!(!generates(true, true, 40, 0, 41)); // menus: no upscaling
        assert!(!generates(false, true, 41, 1, 41));
        assert!(!generates(true, false, 41, 1, 41));
    }

    #[test]
    fn the_pacing_is_the_sdks_unless_asked() {
        let sdk = ffi::PacingTuning::SDK;
        assert_eq!(parse_pacing(""), (sdk, vec![]));
        assert_eq!(parse_pacing("sdk"), (sdk, vec![]));
        let (b, refused) = parse_pacing("b");
        assert!(refused.is_empty());
        assert_eq!((b.safety_margin_ms, b.variance_factor), (0.01, 0.3));
        assert_eq!((b.allow_hybrid_spin, b.hybrid_spin_time, b.allow_wait_for_single_object_on_fence), (false, 2, false));
        let (t, refused) = parse_pacing("b, fence_wait=1 hybrid_spin,hybrid_spin_time=3;variance=0.2,safety_margin_ms=0.5");
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(
            t,
            ffi::PacingTuning {
                safety_margin_ms: 0.5,
                variance_factor: 0.2,
                allow_hybrid_spin: true,
                hybrid_spin_time: 3,
                allow_wait_for_single_object_on_fence: true,
            }
        );
        let (t, refused) = parse_pacing("variance=2,margin=-1,fast,fence_wait=maybe,hybrid_spin=0");
        assert_eq!(t, sdk);
        assert_eq!(refused, ["variance=2", "margin=-1", "fast", "fence_wait=maybe"]);
    }

    #[test]
    fn debug_marks_are_asked_by_number() {
        assert_eq!(debug_flags_of(None), 0);
        assert_eq!(debug_flags_of(Some("0")), 0);
        assert_eq!(debug_flags_of(Some("1")), (1 << 1) | (1 << 2));
        assert_eq!(debug_flags_of(Some("2")), 1 | (1 << 1) | (1 << 4));
    }

    #[test]
    fn presented_rates_must_be_plausible() {
        assert_eq!(presented_rate(100, 220, 60, 1.0), Some(120.0));
        assert_eq!(presented_rate(u32::MAX - 9, 50, 30, 1.0), Some(60.0));
        assert_eq!(presented_rate(100, 120, 60, 1.0), None);
        assert_eq!(presented_rate(100, 400, 60, 1.0), None);
        assert_eq!(presented_rate(100, 160, 0, 1.0), None);
    }

    #[test]
    fn without_the_dll_upscaling_goes_on_and_the_file_is_named() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir.path().join(DLL).is_file());
        assert!(SOURCE.contains("v2.4.0") && SOURCE.contains(DLL));
        let (line, live) = {
            set_status(Status::Missing(dir.path().join(DLL)));
            status_line()
        };
        assert!(
            !live && line.contains(DLL) && line.contains("restart"),
            "{line}"
        );
        set_status(Status::Off);
    }
}
