//! The overlay on the picture: a small fps counter or a compact stats HUD,
//! and a menu for looking into the run and changing settings while playing,
//! drawn with egui by a painter of ours ([`paint`]) on the swap chain's
//! buffer right before it is presented (`crate::host` presenter,
//! `host/panel.rs`).
//!
//! `VICTORY_OVERLAY` (on unless `0`): with it off none of them shows, and
//! F1/F3 do nothing. On, all start hidden:
//! - F3 goes through the HUD's states ([`Hud`]): off, the small fps counter
//!   in the upper left corner, the detailed stats there, the stats panel,
//!   and off again. `VICTORY_HUD=off|counter|detail|panel` picks the one a
//!   run starts with; without it `VICTORY_FPS_COUNTER=1` starts with the
//!   counter, `VICTORY_PANEL=1` with the panel (the panel when both are
//!   set).
//! - F1 opens and closes the menu (Esc closes it too). While it is open it
//!   has the keyboard and the mouse: the title gets neither (the window's
//!   input messages stop at our window procedure, [`input::message`], and
//!   the emulated GameInput reads every key, button and stick as released,
//!   `victory_hle::modules::gameinput`), and the cursor shows.
//!
//! `VICTORY_OVERLAY_SCALE=<factor>` scales both (default 1; the size also
//! follows the picture's height: 1 at 1080 lines).
//!
//! Hidden, a frame costs a look at two flags.

pub mod feed;
pub mod input;
pub(crate) mod lows;
pub(crate) mod paint;
#[cfg(all(test, feature = "diagnostics"))]
mod shots;
pub(crate) mod ui;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

/// Whether the overlay is there at all (`VICTORY_OVERLAY`, on unless `0`).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_OVERLAY").is_none_or(|v| v != "0"))
}

/// The process's working set in bytes (0 if the system does not say): what
/// of it is in RAM now. The RAM rows show it first ([`ui::ram_value`]); the
/// private commit they showed alone holds the card's memory too.
pub(crate) fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } == 0 {
        return 0;
    }
    c.WorkingSetSize as u64
}

/// Whether a card says what the start is doing, from the first present
/// until the title draws its world (`VICTORY_STARTUP_CARD`, `0` or `1`; else
/// what the menu's "Startup card" saved last ([`saved`]); off by default).
pub(crate) fn startup_card() -> bool {
    enabled() && crate::live::STARTUP_CARD.get()
}

/// The overlay's settings kept from run to run: `key=value` lines in
/// `%LOCALAPPDATA%\revictory\overlay.txt`.
fn settings_file() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("revictory").join("overlay.txt"))
}

// Keep overlay.txt read/modify/write transactions together across settings owners.
static SETTINGS_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The value saved for `key`, if any.
pub(crate) fn saved(key: &str) -> Option<String> {
    let _guard = SETTINGS_IO.lock().unwrap_or_else(|e| e.into_inner());
    let text = std::fs::read_to_string(settings_file()?).ok()?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    })
}

/// [`saved`], for the start of a run (the FSR profile and version the
/// menu chose for the next start, read by the launcher).
pub fn saved_setting(key: &str) -> Option<String> {
    saved(key)
}

/// Saves `key=value`, keeping the other keys.
pub(crate) fn save(key: &str, value: &str) {
    let _guard = SETTINGS_IO.lock().unwrap_or_else(|e| e.into_inner());
    save_locked(key, value);
}

fn save_locked(key: &str, value: &str) {
    let Some(path) = settings_file() else { return };
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> =
        old.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key)).map(str::to_owned).collect();
    lines.push(format!("{key}={value}"));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, lines.join("\n") + "\n") {
        tracing::warn!(error = %e, path = %path.display(), "overlay: the settings could not be saved");
    }
}

const CAMERA_ON: u8 = 1;
const CAMERA_DIRTY: u8 = 2;
const CAMERA_INSTALLED: u8 = 4;
static CAMERA: AtomicU8 = AtomicU8::new(0);

/// Called before title execution and before publishing the installed selector.
pub fn preload_camera() {
    fov_choice(false);
    fov_choice(true);
    let choice = std::env::var("VICTORY_FIRST_PERSON").ok().or_else(|| saved("first_person"));
    CAMERA.store(u8::from(choice.as_deref() == Some("1")), Relaxed);
}

pub fn camera_installed() {
    CAMERA.fetch_or(CAMERA_INSTALLED, Relaxed);
}

fn reserve_camera_key(overlay: bool, state: u8) -> bool {
    overlay && state & CAMERA_INSTALLED != 0
}

pub fn camera_key_reserved() -> bool {
    reserve_camera_key(enabled(), CAMERA.load(Relaxed))
}

pub fn first_person() -> bool {
    CAMERA.load(Relaxed) & CAMERA_ON != 0
}

fn toggle_camera() {
    let _ = CAMERA.fetch_update(Relaxed, Relaxed, |state| {
        (state & CAMERA_INSTALLED != 0).then_some((state ^ CAMERA_ON) | CAMERA_DIRTY)
    });
}

/// Presenter owns overlay.txt. An input arriving during the write marks the next frame dirty.
pub(crate) fn flush_camera() {
    if CAMERA.load(Relaxed) & CAMERA_DIRTY != 0 {
        let _guard = SETTINGS_IO.lock().unwrap_or_else(|e| e.into_inner());
        let state = CAMERA.fetch_and(!CAMERA_DIRTY, Relaxed);
        if state & CAMERA_DIRTY != 0 {
            save_locked("first_person", if state & CAMERA_ON != 0 { "1" } else { "0" });
        }
    }
}

#[cfg(test)]
#[test]
fn reserves_f2_only_for_a_working_overlay_camera() {
    assert!(!reserve_camera_key(true, CAMERA_ON));
    assert!(!reserve_camera_key(false, CAMERA_INSTALLED));
    assert!(reserve_camera_key(true, CAMERA_INSTALLED));
}

/// Current FOV choice as a slot in the shared list. Only the overlay changes it during play.
fn fov_choice(vehicle: bool) -> (&'static AtomicU8, &'static [&'static str], &'static str) {
    use victory_core::camera::{FOOT, VEHICLE, index};
    static FOOT_SLOT: OnceLock<AtomicU8> = OnceLock::new();
    static VEH_SLOT: OnceLock<AtomicU8> = OnceLock::new();
    let (slot, values, key, env) = if vehicle {
        (&VEH_SLOT, VEHICLE, "vehicle_fov", "VICTORY_VEHICLE_FOV")
    } else {
        (&FOOT_SLOT, FOOT, "foot_fov", "VICTORY_FOOT_FOV")
    };
    let slot = slot.get_or_init(|| {
        let value = std::env::var(env).ok().or_else(|| saved(key));
        AtomicU8::new(index(values, value.as_deref()) as u8)
    });
    (slot, values, key)
}

/// What the HUD in the upper left corner shows; F3 goes through them in
/// this order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hud {
    Off,
    /// The small fps counter (`ui::counter`).
    Counter,
    /// The detailed stats (`ui::detail`): frame rate and time, the slow
    /// frames of the last half minute, the card, memory by what holds it.
    Detail,
    /// The stats panel (`ui::hud`).
    Panel,
}

impl Hud {
    fn of(v: u8) -> Hud {
        match v {
            1 => Hud::Counter,
            2 => Hud::Detail,
            3 => Hud::Panel,
            _ => Hud::Off,
        }
    }

    /// The state F3 goes to from this one.
    pub(crate) fn next(self) -> Hud {
        match self {
            Hud::Off => Hud::Counter,
            Hud::Counter => Hud::Detail,
            Hud::Detail => Hud::Panel,
            Hud::Panel => Hud::Off,
        }
    }

    /// The state `VICTORY_HUD` names (`off`, `counter`, `detail`, `panel`).
    fn named(v: &str) -> Option<Hud> {
        Some(match v.trim().to_ascii_lowercase().as_str() {
            "off" | "0" => Hud::Off,
            "counter" | "fps" => Hud::Counter,
            "detail" | "detailed" => Hud::Detail,
            "panel" | "full" => Hud::Panel,
            _ => return None,
        })
    }

    /// The state a run starts with: the one `VICTORY_HUD` names (`hud`),
    /// else by `VICTORY_PANEL` and `VICTORY_FPS_COUNTER` (the panel when
    /// both are on).
    fn at_start(hud: Option<&str>, panel: bool, counter: bool) -> Hud {
        if let Some(hud) = hud.and_then(Hud::named) {
            hud
        } else if panel {
            Hud::Panel
        } else if counter {
            Hud::Counter
        } else {
            Hud::Off
        }
    }

    /// Its name in the log.
    fn name(self) -> &'static str {
        match self {
            Hud::Off => "off",
            Hud::Counter => "fps counter",
            Hud::Detail => "detailed stats",
            Hud::Panel => "stats panel",
        }
    }
}

/// The HUD's state ([`Hud`] as a number).
static HUD: AtomicU8 = AtomicU8::new(Hud::Off as u8);
/// The menu is open (and has the input).
static MENU: AtomicBool = AtomicBool::new(false);

fn hud_at_start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let hud = std::env::var("VICTORY_HUD").ok().filter(|v| !v.trim().is_empty());
        if let Some(v) = hud.as_deref().filter(|v| Hud::named(v).is_none()) {
            tracing::warn!(value = v, "overlay: VICTORY_HUD is off, counter, detail or panel; this one is not known");
        }
        let start =
            Hud::at_start(hud.as_deref(), crate::switch::on("VICTORY_PANEL"), crate::switch::on("VICTORY_FPS_COUNTER"));
        HUD.store(start as u8, Relaxed);
    });
}

/// What the HUD shows now (off with the overlay off).
pub(crate) fn hud() -> Hud {
    hud_at_start();
    if enabled() { Hud::of(HUD.load(Relaxed)) } else { Hud::Off }
}

/// Whether the menu is open.
pub(crate) fn menu_open() -> bool {
    enabled() && MENU.load(Relaxed)
}

/// Whether the menu has the keyboard and the mouse: the title must not get
/// them (its window's input messages and the emulated GameInput's readings).
pub fn captured() -> bool {
    MENU.load(Relaxed)
}

/// The HUD's next state (F3): off, fps counter, detailed stats, stats
/// panel, off.
pub(crate) fn toggle_hud() {
    hud_at_start();
    let old = HUD.fetch_update(Relaxed, Relaxed, |v| Some(Hud::of(v).next() as u8)).unwrap_or_else(|v| v);
    let now = Hud::of(old).next();
    tracing::info!(shown = now.name(), "overlay: the HUD (F3)");
}

pub(crate) fn set_menu(open: bool) {
    if !enabled() || MENU.swap(open, Relaxed) == open {
        return;
    }
    tracing::info!(open, "overlay: the menu (F1); while open the title gets no keyboard or mouse");
    input::menu_changed(open);
}

/// The upscaler serving the title's FidelityFX, as the Stats tab names it
/// (`victory_hle::modules::fidelityfx`); `None`: the title's own.
static UPSCALER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Names the upscaler for the Stats tab (read-only there).
pub fn set_upscaler(line: String) {
    *UPSCALER.lock().unwrap_or_else(|e| e.into_inner()) = Some(line);
}

/// The FSR version the menu chose while playing (3 or 4; 0: none chosen).
static FSR_VERSION: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub(crate) fn choose_fsr_version(version: &str) {
    let version = if version == "4" { 4 } else { 3 };
    FSR_VERSION.store(version, std::sync::atomic::Ordering::Relaxed);
}

/// The FSR version the menu chose while playing: 3 or 4.
pub fn fsr_version_chosen() -> Option<u8> {
    match FSR_VERSION.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        version => Some(version),
    }
}

/// Told the frame interval in milliseconds whenever the menu changes it
/// (0: no wait), so the title's own limiter and step follow.
static ON_INTERVAL: std::sync::OnceLock<Box<dyn Fn(f64) + Send + Sync>> = std::sync::OnceLock::new();

pub fn on_frame_interval(f: impl Fn(f64) + Send + Sync + 'static) {
    let _ = ON_INTERVAL.set(Box::new(f));
}

pub(crate) fn frame_interval(ms: f64) {
    if let Some(f) = ON_INTERVAL.get() {
        f(ms);
    }
}

/// What [`set_upscaler`] named last.
pub(crate) fn upscaler() -> Option<String> {
    UPSCALER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Pixels per egui point for a picture `height` lines high, at the scale
/// asked for (`crate::live::OVERLAY_SCALE`, from `VICTORY_OVERLAY_SCALE`).
pub(crate) fn pixels_per_point(height: u32, user: f32) -> f32 {
    ((height as f32 / 1080.0).clamp(0.75, 3.0) * user).clamp(0.5, 6.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_follows_the_picture() {
        assert_eq!(pixels_per_point(1080, 1.0), 1.0);
        assert_eq!(pixels_per_point(2160, 1.0), 2.0);
        assert_eq!(pixels_per_point(720, 1.0), 0.75);
        assert_eq!(pixels_per_point(1440, 1.5), 2.0);
    }

    /// F3 goes off, counter, detail, panel, off; the switches pick the
    /// start, the panel when both are on, `VICTORY_HUD` over both.
    #[test]
    fn the_hud_states_go_round_in_order() {
        assert_eq!(Hud::Off.next(), Hud::Counter);
        assert_eq!(Hud::Counter.next(), Hud::Detail);
        assert_eq!(Hud::Detail.next(), Hud::Panel);
        assert_eq!(Hud::Panel.next(), Hud::Off);
        for h in [Hud::Off, Hud::Counter, Hud::Detail, Hud::Panel] {
            assert_eq!(Hud::of(h as u8), h);
        }
        assert_eq!(Hud::at_start(None, false, false), Hud::Off);
        assert_eq!(Hud::at_start(None, false, true), Hud::Counter);
        assert_eq!(Hud::at_start(None, true, false), Hud::Panel);
        assert_eq!(Hud::at_start(None, true, true), Hud::Panel);
        assert_eq!(Hud::at_start(Some("detail"), false, false), Hud::Detail);
        assert_eq!(Hud::at_start(Some(" Detail "), true, true), Hud::Detail);
        assert_eq!(Hud::at_start(Some("off"), true, false), Hud::Off);
        assert_eq!(Hud::at_start(Some("counter"), false, false), Hud::Counter);
        assert_eq!(Hud::at_start(Some("panel"), false, false), Hud::Panel);
        // A value not known leaves it to the others.
        assert_eq!(Hud::at_start(Some("huge"), false, true), Hud::Counter);
    }
}
