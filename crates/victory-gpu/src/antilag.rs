//! AMD Radeon Anti-Lag 2 (`VICTORY_ANTILAG2=1`, off by default): the driver
//! holds the start of the title's game tick back, right before the tick reads
//! the pads, so that the frame reaches the card when the card is free and no
//! frame waits in a queue. That shortens the time from a pad's input to the
//! frame showing it when the card is the limit. It adds no frames.
//!
//! How (AMD's Anti-Lag 2 SDK, `ffx_antilag2_dx12.h`, MIT; as jaxe's
//! `jaxe-gpu\src\antilag.rs` does it, GPL-3.0; written anew here): the
//! driver's extension module `amdxc64.dll` (loaded by the AMD driver with
//! the device) exports `AmdExtD3DCreateInterface`, which gives the
//! interface `IAmdExtAntiLagApi` on our host device. Its one method takes a
//! state block (version 1, 32 bytes: mode 1 on, 2 off, and a frame limit),
//! or null once a frame, where the driver may wait. Made where the host
//! device is made ([`device_made`], off at first as the SDK's Initialize
//! does), then [`tick_begins`] at the title's game tick
//! (`victory_loader::tick_hook`) turns it on and calls it once a tick.
//!
//! Frame limit: 0 (none of the driver's own); our frame clock keeps its cap
//! (`VICTORY_FRAME_INTERVAL_MS`). Handing the cap to the driver is a later
//! experiment (`hdr-antilag-fable-1206.md`, 2b, package A3).
//!
//! Not with FidelityFX frame generation (yet): that needs the SDK's frame
//! type marks (package A2). While generation is on, the state is off (said
//! when it changes); generation switched off in the menu turns it on again.
//! Not with `VICTORY_FRAME_FOLLOW=1` either: two holds at two places would
//! fight. Nothing on a card or driver without the interface (said once).
//!
//! The interface lives as long as the host device (the process).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering::Relaxed};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::{GUID, HRESULT, Interface};

/// `IAmdExtAntiLagApi`.
const IID_ANTI_LAG: GUID = GUID::from_u128(0x44085fbe_e839_40c5_bf38_0ebc5ab4d0a6);

/// The state block's modes.
const MODE_ON: u32 = 1;
const MODE_OFF: u32 = 2;

/// The SDK's `APIData_v1`.
#[repr(C)]
struct StateV1 {
    size: u32,
    version: u32,
    mode: u32,
    control: *const u8,
    control_len: u32,
    max_fps: u32,
}
const _: () = assert!(size_of::<StateV1>() == 32);

impl StateV1 {
    fn new(mode: u32, max_fps: u32) -> StateV1 {
        StateV1 { size: size_of::<StateV1>() as u32, version: 1, mode, control: std::ptr::null(), control_len: 0, max_fps }
    }
}

/// `IUnknown` and the interface's one method, `UpdateAntiLagState`.
#[repr(C)]
struct Vtbl {
    _query: usize,
    _add_ref: usize,
    _release: usize,
    update: unsafe extern "system" fn(this: *mut c_void, data: *mut c_void) -> HRESULT,
}

struct Api(*mut c_void);
// SAFETY: the driver's interface; after it is made only the title's tick
// thread calls it (one tick at a time), as the SDK's Update is called.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

impl Api {
    fn update(&self, data: *mut c_void) -> HRESULT {
        // SAFETY: a live interface from the driver; its first word is its
        // method table.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).update)(self.0, data)
        }
    }

    fn set(&self, mode: u32) -> HRESULT {
        let mut state = StateV1::new(mode, MAX_FPS);
        self.update((&raw mut state).cast())
    }
}

/// The frame limit handed to the driver: none (package A3 may change it).
const MAX_FPS: u32 = 0;

/// The interface, once made on the host device.
static API: OnceLock<Api> = OnceLock::new();
/// The mode last sent (off as made).
static MODE: AtomicU32 = AtomicU32::new(MODE_OFF);
/// Whether the tick hook is placed: 0 not said yet, 1 no, 2 yes.
static HOOK: AtomicU8 = AtomicU8::new(0);
/// Why it is not on, for the meter's line: 0 on or not asked, else one of
/// [`WHY`].
static OFF_BECAUSE: AtomicU8 = AtomicU8::new(0);
const WHY: [&str; 5] = ["on", "off (not there)", "off (the tick hook is not placed)", "off (VICTORY_FRAME_FOLLOW)", "off (frame generation)"];

/// Whether `VICTORY_ANTILAG2` asks for it (`1`, `on`, `true`; read once).
pub fn asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| crate::tick_meter::parse(std::env::var("VICTORY_ANTILAG2").ok().as_deref()))
}

/// Whether the title's tick is to be hooked: Anti-Lag 2 or the tick meter
/// (`VICTORY_TICK_METER`) asked for. Nothing is hooked otherwise.
pub fn hook_wanted() -> bool {
    asked() || crate::tick_meter::on()
}

/// The loader's word on the tick hook (`victory_loader::tick_hook`), before
/// the title runs.
pub fn tick_hook_placed(placed: bool) {
    HOOK.store(1 + u8::from(placed), Relaxed);
    if asked() && !placed {
        OFF_BECAUSE.store(2, Relaxed);
        tracing::warn!("Anti-Lag 2: the tick hook is not placed for this build: off (VICTORY_ANTILAG2)");
    }
}

/// For the meter's line: on, off and why, or not asked.
pub(crate) fn state() -> &'static str {
    if !asked() {
        return "not asked for";
    }
    WHY[usize::from(OFF_BECAUSE.load(Relaxed)).min(WHY.len() - 1)]
}

/// Where the host device is made: the interface, if asked for and the tick
/// hook is placed. One line says what became of it.
pub(crate) fn device_made(device: &ID3D12Device) {
    if !asked() || HOOK.load(Relaxed) != 2 {
        return;
    }
    if crate::switch::on("VICTORY_FRAME_FOLLOW") {
        OFF_BECAUSE.store(3, Relaxed);
        tracing::warn!(
            "Anti-Lag 2: off, as VICTORY_FRAME_FOLLOW holds frames too (at the frame clock's wait): two holds at two places would fight; \
             unset one of them (VICTORY_ANTILAG2)"
        );
        return;
    }
    match create(device) {
        Ok(api) => {
            let _ = API.set(api);
            tracing::info!(
                "Anti-Lag 2: on (driver interface found); the driver may hold the title's game tick before it reads the pads, \
                 no frame limit of its own (our frame clock keeps its cap) (VICTORY_ANTILAG2)"
            );
        }
        Err(why) => {
            OFF_BECAUSE.store(1, Relaxed);
            tracing::warn!("Anti-Lag 2 asked for, but not there: {why} (VICTORY_ANTILAG2)");
        }
    }
}

fn create(device: &ID3D12Device) -> Result<Api, String> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::core::s;
    type Create = unsafe extern "system" fn(outer: *mut c_void, riid: *const GUID, out: *mut *mut c_void) -> HRESULT;
    // SAFETY: a plain lookup of a module the AMD driver loads with the
    // device; not loaded (another card's driver): an error.
    let module = unsafe { GetModuleHandleA(s!("amdxc64.dll")) }
        .map_err(|_| "no amdxc64.dll in the process (not an AMD card, or not its driver)".to_owned())?;
    // SAFETY: as above.
    let proc = unsafe { GetProcAddress(module, s!("AmdExtD3DCreateInterface")) }
        .ok_or("amdxc64.dll has no AmdExtD3DCreateInterface (a driver too old?)")?;
    // SAFETY: the driver's export, of the signature AMD's SDK gives it.
    let create: Create = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(proc) };
    let mut out = std::ptr::null_mut();
    // SAFETY: the host device as the outer object, as the SDK passes it; out
    // is ours.
    let hr = unsafe { create(device.as_raw(), &IID_ANTI_LAG, &mut out) };
    if hr.is_err() || out.is_null() {
        return Err(format!("the driver gives no Anti-Lag 2 interface ({hr:?}; a driver older than Adrenalin 24.7.1, or a card older than the RX 5000 series?)"));
    }
    let api = Api(out);
    // Off at first, as the SDK's Initialize; the first tick turns it on.
    let hr = api.set(MODE_OFF);
    if hr.is_err() {
        return Err(format!("the driver refused Anti-Lag 2's state ({hr:?})"));
    }
    Ok(api)
}

/// Whether FidelityFX frame generation is in use now: its swap chain made
/// and generation switched on.
fn generating() -> bool {
    crate::framegen::loaded() && crate::live::FRAMEGEN.get()
}

/// Called by the title's game tick before its own code
/// (`victory_loader::tick_hook`): Anti-Lag 2's per-frame call, where the
/// driver may wait, then the tick meter. Must not unwind.
pub extern "system" fn tick_begins() {
    let waited = API.get().map(|api| {
        let mode = if generating() { MODE_OFF } else { MODE_ON };
        if MODE.load(Relaxed) != mode {
            MODE.store(mode, Relaxed);
            let hr = api.set(mode);
            if mode == MODE_OFF {
                OFF_BECAUSE.store(4, Relaxed);
                tracing::info!(
                    ?hr,
                    "Anti-Lag 2: off while FidelityFX frame generation is on (VICTORY_FSR_FRAMEGEN; with generation it comes later)"
                );
            } else {
                OFF_BECAUSE.store(0, Relaxed);
                tracing::info!(?hr, "Anti-Lag 2: on at the title's game tick (VICTORY_ANTILAG2)");
            }
        }
        // The driver's wait (none while off).
        let began = Instant::now();
        let _ = api.update(std::ptr::null_mut());
        began.elapsed()
    });
    crate::tick_meter::tick(waited.filter(|_| MODE.load(Relaxed) == MODE_ON));
}

/// At each of the title's pad readings (`current_reading`): the tick meter
/// counts them (one load while it is off).
pub fn input_read() {
    crate::tick_meter::input_read();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_block_is_the_sdks() {
        let s = StateV1::new(MODE_ON, 0);
        assert_eq!(s.size, 32);
        assert_eq!(s.version, 1);
        assert_eq!(std::mem::offset_of!(StateV1, mode), 8);
        assert_eq!(std::mem::offset_of!(StateV1, control), 16);
        assert_eq!(std::mem::offset_of!(StateV1, control_len), 24);
        assert_eq!(std::mem::offset_of!(StateV1, max_fps), 28);
        assert_eq!(format!("{IID_ANTI_LAG:?}").to_lowercase(), "44085fbe-e839-40c5-bf38-0ebc5ab4d0a6");
    }

    /// Without the switch nothing is made and the tick does nothing.
    #[test]
    fn unasked_is_a_no_op() {
        if std::env::var_os("VICTORY_ANTILAG2").is_some() || std::env::var_os("VICTORY_TICK_METER").is_some() {
            return;
        }
        assert!(!asked());
        assert!(!hook_wanted());
        assert_eq!(state(), "not asked for");
        tick_begins();
        assert!(API.get().is_none());
    }
}
