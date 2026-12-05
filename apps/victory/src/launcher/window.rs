//! The launcher's window, drawn by us (GDI+ for artwork, translucent dusk-plum
//! layers, and vector shapes; GDI for ClearType text). Styled after GTA VI's
//! native Settings & Pause UI over the Vice City waterfront illustration, with
//! the GTA VI-styled ReVIctory emblem centered on Home and a persistent bottom
//! launch dock with Play on the right.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::EM_SETCUEBANNER;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OPENFILENAMEW,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, GetDpiForSystem, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, ReleaseCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::UI::Shell::SHCreateMemStream;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use victory_hle::modules::gameinput::controls::{self as ctl, BINDINGS, Controls};

use super::choices::{
    CAPS, Choices, INPLACE_MODES, OUTPUTS, PADS, PROFILES, THREAD_PROFILES, extra, logical_cpus, thread_counts, threads_for,
};
use super::{
    BUSY, CANCELLED_CODE, CacheHealth, Job, Progress, TITLE, cancel, fmt_num, home, keep, keep_controls, kept,
    kept_controls, probe_cache, start, wide,
};

/// A job is over: its exit code, and what it was.
pub(super) const DONE: u32 = WM_APP + 1;
const MOUSE_LEAVE: u32 = 0x2a3;
const EXE: i32 = 100;
const EXTRA: i32 = 101;

const WIDTH: i32 = 1152;
const HEIGHT: i32 = 648;
const TOP_H: i32 = 52;
const BOTTOM_Y: i32 = 560;
const BOTTOM_H: i32 = HEIGHT - BOTTOM_Y;

// Embedded Vice City waterfront background and GTA VI-styled ReVIctory emblem.
const BACKGROUND_BYTES: &[u8] = include_bytes!("../../assets/background.jpg");
const LOGO_BYTES: &[u8] = include_bytes!("../../assets/logo.png");

// GTA VI dusk violet-plum palette (matched to the in-game F1 overlay & GTA VI menus).
// 0xRRGGBB for GDI text; 0xAARRGGBB for GDI+ alpha-blended fills & gradients.
const NIGHT_RGB: u32 = 0x161022;
const FIELD_RGB: u32 = 0x231736;
const INK: u32 = 0xf6f2fa;
const SUBTEXT: u32 = 0xd0c4de;
const DIM: u32 = 0xb0a2c2;
const FAINT: u32 = 0x8b7ca1;
const INK_DARK: u32 = 0x181020;

const ROSE: u32 = 0xf68ab2;
const ROSE_TOGGLE: u32 = 0xf898b6;
const ROSE_BRIGHT: u32 = 0xff72a8;
const ROSE_HOT: u32 = 0xff8bbd;
const ORANGE: u32 = 0xff9e5c;
const ORANGE_HOT: u32 = 0xffb77d;
const TEAL: u32 = 0x44daca;
const AMBER: u32 = 0xffc660;
const CLOSE_HOT: u32 = 0xd9385e;

const TOP_BAR_ARGB: u32 = 0xd8171124;
const BOTTOM_BAR_ARGB: u32 = 0xe8140d20;
const SHELL_TOP_ARGB: u32 = 0xe02c1840;
const SHELL_BOT_ARGB: u32 = 0xde642c60;
const HAIRLINE_ARGB: u32 = 0x2cffffff;
const HAIRLINE_SOFT_ARGB: u32 = 0x1effffff;
const BORDER_CRISP_ARGB: u32 = 0x44ffffff;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Home,
    Graphics,
    Performance,
    Controls,
    /// A PlayStation pad: what its buttons do, and the PS5 build's effects.
    PlayStation,
    Tools,
}

impl Tab {
    const ALL: [Tab; 6] = [Tab::Home, Tab::Graphics, Tab::Performance, Tab::Controls, Tab::PlayStation, Tab::Tools];

    fn prev(self) -> Tab {
        let i = Self::ALL.iter().position(|&t| t == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    fn next(self) -> Tab {
        let i = Self::ALL.iter().position(|&t| t == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scope {
    Global,
    Tab(Tab),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum What {
    // Top bar & window controls
    TabHome,
    TabGraphics,
    TabPerformance,
    TabControls,
    TabPlayStation,
    TabTools,
    Minimize,
    Close,
    // Home screen
    HomeSummary,
    // Graphics tab
    Fsr,
    FsrVersion,
    Framegen,
    FramegenVersion,
    Cap,
    Console,
    Borderless,
    RayTracing,
    Output,
    // Performance tab
    Fast,
    Stream,
    Soft,
    Log,
    GpuOpt,
    Inplace,
    Threads,
    Safe,
    Defaults,
    // Controls tab: a row of `CONTROL_ROWS`, and the mouse
    Bind(u8),
    MouseSens,
    InvertY,
    MouseLook,
    ResetControls,
    // Game & Tools tab
    Browse,
    Prepare,
    SkipIntro,
    // PS5 PAD tab: a row of `PS_ROWS`, and the pad effects
    PsRow(u8),
    Pad,
    Shaders,
    Warm,
    WarmAll,
    ToolsLogs,
    // Bottom launch dock
    StatusArea,
    Play,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tab,
    WinBtn,
    HomePill,
    /// A GTA VI flat row with `< Value >` stepping.
    Step,
    /// A GTA VI flat row with a rose-pink pill switch.
    Switch,
    Button,
    BottomLink,
    /// A row of the Controls tab: what a pad input does and its keys.
    Bind,
}

struct Widget {
    what: What,
    scope: Scope,
    kind: Kind,
    label: &'static str,
    help: &'static str,
    at: [i32; 4],
}

const fn row(what: What, tab: Tab, kind: Kind, label: &'static str, y: i32, help: &'static str) -> Widget {
    Widget { what, scope: Scope::Tab(tab), kind, label, help, at: [42, y, 640, 40] }
}

const fn perf_row(what: What, kind: Kind, label: &'static str, y: i32, help: &'static str) -> Widget {
    Widget { what, scope: Scope::Tab(Tab::Performance), kind, label, help, at: [42, y, 640, 36] }
}

const fn button(what: What, scope: Scope, label: &'static str, at: [i32; 4], help: &'static str) -> Widget {
    Widget { what, scope, kind: Kind::Button, label, help, at }
}

/// A part of the drawn pad a row of the Controls tab points at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    LeftTrigger,
    LeftBumper,
    RightTrigger,
    RightBumper,
    View,
    Menu,
    LeftStick,
    RightStick,
    PadUp,
    PadDown,
    PadLeft,
    PadRight,
    FaceY,
    FaceX,
    FaceB,
    FaceA,
}

/// A row of the Controls tab: what the pad input does on foot, the pad's
/// name for it, its bindings (`controls::BINDINGS`; a stick's four are up,
/// down, left, right), the part of the drawn pad it is, and its leader
/// line: from the row's edge along its middle to the first point, then on
/// through the others (from the pad's middle, [`PAD_CENTER`]). The rows of a
/// column go down in the order their lines reach the pad, so that none
/// crosses another.
struct ControlRow {
    action: &'static str,
    tag: &'static str,
    bindings: &'static [usize],
    part: Part,
    route: &'static [(i32, i32)],
}

const fn control(action: &'static str, tag: &'static str, bindings: &'static [usize], part: Part, route: &'static [(i32, i32)]) -> ControlRow {
    ControlRow { action, tag, bindings, part, route }
}

/// Left column, then right, each from the top of the pad down.
const CONTROL_ROWS: [ControlRow; 18] = [
    control("Aim", "LT", &[6], Part::LeftTrigger, &[(-198, -150), (-167, -136)]),
    control("Holster", "LB", &[4], Part::LeftBumper, &[(-198, -114), (-177, -108)]),
    control("Map", "VIEW", &[10], Part::View, &[(-44, -78), (-30, -63)]),
    control("Run", "L3", &[8], Part::LeftStick, &[(-198, -42), (-134, -40)]),
    control("Move", "L STICK", &[16, 17, 18, 19], Part::LeftStick, &[(-166, -6), (-126, -20)]),
    control("D-pad Up", "D-PAD \u{2191}", &[12], Part::PadUp, &[(-152, 30), (-118, 0), (-67, 0)]),
    control("D-pad Left", "D-PAD \u{2190}", &[14], Part::PadLeft, &[(-146, 66), (-83, 20)]),
    control("D-pad Down", "D-PAD \u{2193}", &[13], Part::PadDown, &[(-126, 102), (-62, 43)]),
    control("D-pad Right", "D-PAD \u{2192}", &[15], Part::PadRight, &[(-76, 138), (-38, 27)]),
    control("Shoot", "RT", &[7], Part::RightTrigger, &[(198, -150), (167, -136)]),
    control("Cover", "RB", &[5], Part::RightBumper, &[(198, -114), (177, -108)]),
    control("Pause", "MENU", &[11], Part::Menu, &[(44, -78), (30, -63)]),
    control("Interact", "Y", &[3], Part::FaceY, &[(184, -42), (120, -53)]),
    control("Crouch", "B", &[1], Part::FaceB, &[(184, -6), (144, -29)]),
    control("Melee", "X", &[2], Part::FaceX, &[(168, 30), (120, -18), (95, -29)]),
    control("Jump / Climb", "A", &[0], Part::FaceA, &[(184, 66), (116, 2)]),
    control("Look behind", "R3", &[9], Part::RightStick, &[(144, 102), (70, 30)]),
    control("Look", "R STICK", &[20, 21, 22, 23], Part::RightStick, &[(114, 138), (60, 44)]),
];

/// A PlayStation face button's symbol, drawn (no font has all four).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Symbol {
    Triangle,
    Circle,
    Cross,
    Square,
}

/// A row of the PS5 PAD tab: a row of [`CONTROL_ROWS`] (its action and
/// keys) under the PlayStation pad's name, the part of the drawn DualSense
/// it is, and its leader line, as [`ControlRow`]'s. The PlayStation pad's
/// D-pad sits above its left stick and its sticks low in the middle, so the
/// rows go in another order than the Controls tab's.
struct PsRow {
    control: usize,
    tag: &'static str,
    symbol: Option<Symbol>,
    part: Part,
    route: &'static [(i32, i32)],
}

const fn ps(control: usize, tag: &'static str, symbol: Option<Symbol>, part: Part, route: &'static [(i32, i32)]) -> PsRow {
    PsRow { control, tag, symbol, part, route }
}

/// Left column, then right, each in the order their lines reach the pad.
/// What the HID reader makes of each: cross, circle, square and triangle
/// are the Xbox pad's A, B, X and Y, Create (and the touchpad's click) View,
/// Options Menu (`gameinput/hid.rs`).
const PS_ROWS: [PsRow; 18] = [
    ps(0, "L2", None, Part::LeftTrigger, &[(-180, -150), (-160, -136)]),
    ps(1, "L1", None, Part::LeftBumper, &[(-186, -114), (-170, -106)]),
    ps(2, "CREATE", None, Part::View, &[(-150, -78), (-104, -88)]),
    ps(5, "D-PAD \u{2191}", None, Part::PadUp, &[(-180, -42), (-150, -66), (-137, -60)]),
    ps(6, "D-PAD \u{2190}", None, Part::PadLeft, &[(-176, -6), (-156, -38)]),
    ps(7, "D-PAD \u{2193}", None, Part::PadDown, &[(-152, 30), (-130, -14)]),
    ps(8, "D-PAD \u{2192}", None, Part::PadRight, &[(-118, 66), (-112, -33)]),
    ps(3, "L3", None, Part::LeftStick, &[(-98, 102), (-66, 38)]),
    ps(4, "L STICK", None, Part::LeftStick, &[(-56, 138), (-52, 44)]),
    ps(9, "R2", None, Part::RightTrigger, &[(180, -150), (160, -136)]),
    ps(10, "R1", None, Part::RightBumper, &[(186, -114), (170, -106)]),
    ps(11, "OPTIONS", None, Part::Menu, &[(150, -78), (104, -88)]),
    ps(12, "TRIANGLE", Some(Symbol::Triangle), Part::FaceY, &[(180, -42), (150, -66), (140, -64)]),
    ps(13, "CIRCLE", Some(Symbol::Circle), Part::FaceB, &[(176, -6), (160, -32)]),
    ps(15, "CROSS", Some(Symbol::Cross), Part::FaceA, &[(152, 30), (133, -8)]),
    ps(14, "SQUARE", Some(Symbol::Square), Part::FaceX, &[(116, 66), (108, -30)]),
    ps(16, "R3", None, Part::RightStick, &[(98, 102), (66, 38)]),
    ps(17, "R STICK", None, Part::RightStick, &[(56, 138), (52, 44)]),
];

const PS_HELP: &str = "This button of a DualSense or DualShock 4, what it does on foot, and the keyboard's keys for the same. Click to change the keys (Controls tab).";

const fn ps_row(i: usize) -> Widget {
    let (x, y) = if i < 9 { (30, 96 + 36 * i as i32) } else { (786, 96 + 36 * (i as i32 - 9)) };
    Widget { what: What::PsRow(i as u8), scope: Scope::Tab(Tab::PlayStation), kind: Kind::Bind, label: CONTROL_ROWS[PS_ROWS[i].control].action, help: PS_HELP, at: [x, y, 336, 32] }
}

/// The drawn pad's middle on the Controls tab.
const PAD_CENTER: (i32, i32) = (576, 262);
/// A stick row's four bindings, in its order.
const DIRECTIONS: [&str; 4] = ["UP", "DOWN", "LEFT", "RIGHT"];
/// Mouse look speeds the stepper goes through.
const SENS_STEPS: [f32; 12] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.75, 3.0];

const BIND_HELP: &str = "Click, then press a key or mouse button: it becomes the first key. Right-click adds an extra key (three at most), middle-click puts the default back. Esc cancels, Delete keeps only the first key.";
const STICK_HELP: &str = "Click, then press the keys for up, down, left and right in turn. Right-click adds extra keys the same way, middle-click puts the defaults back. Esc stops, Delete keeps only the first keys.";

const fn bind_row(i: usize) -> Widget {
    let (x, y) = if i < 9 { (30, 96 + 36 * i as i32) } else { (786, 96 + 36 * (i as i32 - 9)) };
    let help = if CONTROL_ROWS[i].bindings.len() == 4 { STICK_HELP } else { BIND_HELP };
    Widget { what: What::Bind(i as u8), scope: Scope::Tab(Tab::Controls), kind: Kind::Bind, label: CONTROL_ROWS[i].action, help, at: [x, y, 336, 32] }
}

const WIDGETS: [Widget; 77] = [
    // --- Global top bar ---
    Widget { what: What::TabHome, scope: Scope::Global, kind: Kind::Tab, label: "HOME", help: "Launcher home screen.", at: [280, 12, 92, 28] },
    Widget { what: What::TabGraphics, scope: Scope::Global, kind: Kind::Tab, label: "GRAPHICS", help: "Upscaling, frame generation, frame cap, and display options.", at: [374, 12, 112, 28] },
    Widget { what: What::TabPerformance, scope: Scope::Global, kind: Kind::Tab, label: "PERFORMANCE", help: "Renderer optimizations, presets, and launch overrides.", at: [488, 12, 132, 28] },
    Widget { what: What::TabControls, scope: Scope::Global, kind: Kind::Tab, label: "CONTROLS", help: "Keyboard and mouse: which keys press which button of the game's pad, mouse look and its speed.", at: [622, 12, 116, 28] },
    Widget { what: What::TabPlayStation, scope: Scope::Global, kind: Kind::Tab, label: "PS5 PAD", help: "A DualSense or DualShock 4: what each button does, and the PS5 build's adaptive triggers, light bar and haptics.", at: [874, 12, 112, 28] },
    Widget { what: What::TabTools, scope: Scope::Global, kind: Kind::Tab, label: "GAME & TOOLS", help: "Game executable location, shader translation, and pipeline warming.", at: [740, 12, 132, 28] },
    Widget { what: What::Minimize, scope: Scope::Global, kind: Kind::WinBtn, label: "\u{2014}", help: "Minimize launcher.", at: [1068, 12, 34, 28] },
    Widget { what: What::Close, scope: Scope::Global, kind: Kind::WinBtn, label: "\u{2715}", help: "Save settings and close launcher.", at: [1106, 12, 34, 28] },
    // --- Home tab ---
    Widget { what: What::HomeSummary, scope: Scope::Tab(Tab::Home), kind: Kind::HomePill, label: "Profile", help: "Click to configure Graphics and Performance settings.", at: [266, 456, 620, 40] },
    // --- Graphics tab ---
    row(What::Fsr, Tab::Graphics, Kind::Step, "Upscaler", 104, "AMD's PC upscaler in place of the game's own. Lower profiles free up the graphics card, not the processor."),
    row(What::FsrVersion, Tab::Graphics, Kind::Step, "FSR version", 146, "FSR 4 where the graphics card has it, or FSR 3.1. Can also be changed in game (F1)."),
    row(What::Framegen, Tab::Graphics, Kind::Switch, "Frame generation", 188, "A frame made between each two of the game's. Needs the FSR upscaler. Can be switched in game (F1)."),
    row(What::FramegenVersion, Tab::Graphics, Kind::Step, "Generated by", 230, "FSR 4's frame generation ghosts less; FSR 3.1's is there for cards without it."),
    row(What::Cap, Tab::Graphics, Kind::Step, "Frame cap", 320, "The game's frame rate. Can be changed in game (F1), and is kept."),
    row(What::Console, Tab::Graphics, Kind::Step, "Console", 362, "The console the game believes it runs on: it picks its resolution and memory by it."),
    row(What::Borderless, Tab::Graphics, Kind::Switch, "Borderless full screen", 404, "The picture over the whole screen, without a window frame."),
    row(What::RayTracing, Tab::Graphics, Kind::Switch, "Ray-traced lighting", 446, "The game's own ray-traced indirect light: better lit interiors, about a third slower."),
    row(What::Output, Tab::Graphics, Kind::Step, "FSR output", 488, "The size the FSR upscaler makes the picture at, and the swap chain's: 4K as the console, or 1440p for a 1440p screen (the game is given Series S's video settings for it, its menus at their size). Needs the FSR upscaler."),
    // --- Performance tab ---
    perf_row(What::Fast, Kind::Switch, "Fast renderer", 90, "The renderer settings measured to save time. Recommended."),
    perf_row(What::Stream, Kind::Switch, "Larger streaming limits", 128, "The game's streaming limits raised from the console's. Recommended."),
    perf_row(What::Soft, Kind::Switch, "Software page table", 166, "Streams through a page table of ours: no freezes while driving. Recommended."),
    perf_row(What::Log, Kind::Switch, "Write a log", 204, "A log of each run in the logs folder."),
    perf_row(What::GpuOpt, Kind::Switch, "Extra GPU optimizations", 242, "Enables submission-time prep (full), aggressive barrier joining, enhanced target barriers, 256 KiB VRAM buffer placement, and fast legacy-mul shaders (requires Translate + Warm Used)."),
    perf_row(What::Inplace, Kind::Step, "In-place memory", 280, "Exposes title RAM directly to the GPU (ID3D12Device13) instead of shadow-copying it. Pins up to 4 GiB of RAM up front; no shader rebuild needed."),
    perf_row(What::Threads, Kind::Step, "Worker threads", 318, "Command-list translator (thin) and host-copy refresh (wide) threads. Auto scales to your CPU core count."),
    button(What::Safe, Scope::Tab(Tab::Performance), "SAFE SETTINGS", [42, 392, 312, 36], "Turns the newer, faster ways off: the first thing to try when something is wrong."),
    button(What::Defaults, Scope::Tab(Tab::Performance), "RESTORE DEFAULTS", [370, 392, 312, 36], "Everything as it is recommended. The game's place stays."),
    // --- Controls tab ---
    bind_row(0),
    bind_row(1),
    bind_row(2),
    bind_row(3),
    bind_row(4),
    bind_row(5),
    bind_row(6),
    bind_row(7),
    bind_row(8),
    bind_row(9),
    bind_row(10),
    bind_row(11),
    bind_row(12),
    bind_row(13),
    bind_row(14),
    bind_row(15),
    bind_row(16),
    bind_row(17),
    Widget { what: What::MouseSens, scope: Scope::Tab(Tab::Controls), kind: Kind::Step, label: "Mouse sensitivity", help: "How far a move of the mouse turns the camera. The game's own look sensitivity (its settings) applies on top.", at: [30, 472, 336, 36] },
    Widget { what: What::InvertY, scope: Scope::Tab(Tab::Controls), kind: Kind::Switch, label: "Invert mouse Y", help: "Moving the mouse forward looks down.", at: [382, 472, 190, 36] },
    Widget { what: What::MouseLook, scope: Scope::Tab(Tab::Controls), kind: Kind::Switch, label: "Mouse look", help: "A click in the game's window gives it the mouse to look around with (the cursor hides); Esc, F1 or leaving the window gives it back. Off: the mouse only presses its buttons.", at: [580, 472, 190, 36] },
    button(What::ResetControls, Scope::Tab(Tab::Controls), "RESET CONTROLS", [786, 472, 336, 36], "Every key and mouse setting back to its default: the game's pad layout on foot, the PC way."),
    // --- PS5 PAD tab ---
    ps_row(0),
    ps_row(1),
    ps_row(2),
    ps_row(3),
    ps_row(4),
    ps_row(5),
    ps_row(6),
    ps_row(7),
    ps_row(8),
    ps_row(9),
    ps_row(10),
    ps_row(11),
    ps_row(12),
    ps_row(13),
    ps_row(14),
    ps_row(15),
    ps_row(16),
    ps_row(17),
    Widget { what: What::Pad, scope: Scope::Tab(Tab::PlayStation), kind: Kind::Step, label: "Pad effects", help: "DualSense: the PS5 build's adaptive triggers, light bar, haptics (over USB only) and rumble. DualShock 4: its light bar. Off: the pad still works (buttons, sticks, rumble).", at: [30, 472, 470, 36] },
    // --- Game & Tools tab ---
    button(What::Browse, Scope::Tab(Tab::Tools), "BROWSE", [572, 106, 110, 40], "Where the game is. Found by itself if this program is in the game's folder."),
    row(What::Prepare, Tab::Tools, Kind::Switch, "Translate and warm before playing", 198, "Does both before every start. Quick when there is nothing new."),
    row(What::SkipIntro, Tab::Tools, Kind::Switch, "Skip starting intro", 240, "Skips only the game's 4K startup intro movie. In-game cutscenes, TVs, phone calls, and menu backgrounds still play normally."),
    button(What::Shaders, Scope::Tab(Tab::Tools), "TRANSLATE", [42, 336, 204, 42], "Translates the game's shaders ahead of time. Once after each update; may take a while."),
    button(What::Warm, Scope::Tab(Tab::Tools), "WARM USED", [260, 336, 204, 42], "Compiles what you have met so far, so it does not stutter next time."),
    button(What::WarmAll, Scope::Tab(Tab::Tools), "WARM ALL", [478, 336, 204, 42], "Compiles everything ever recorded. Long the first time; goes on where it was stopped."),
    button(What::ToolsLogs, Scope::Tab(Tab::Tools), "OPEN LOGS FOLDER", [42, 438, 240, 40], "Opens the folder where run logs and launcher output are kept."),
    // --- Global bottom bar ---
    Widget { what: What::StatusArea, scope: Scope::Global, kind: Kind::BottomLink, label: "System status", help: "Click to open Game & Tools or locate the game executable.", at: [28, 572, 850, 64] },
    button(What::Play, Scope::Global, "PLAY", [896, 578, 228, 52], "Starts the game. This window comes back when it ends."),
];

/// Decoded GDI+ bitmaps kept for the process's life.
struct Assets {
    background: usize,
    logo: usize,
    logo_w: u32,
    logo_h: u32,
}

static ASSETS: OnceLock<Assets> = OnceLock::new();

fn decode_bitmap(bytes: &[u8]) -> (usize, u32, u32) {
    // SAFETY: `SHCreateMemStream` copies `bytes` into an in-memory COM IStream;
    // GDI+ decodes the image and takes its own ref if needed, then we release ours.
    unsafe {
        let stream = SHCreateMemStream(bytes.as_ptr(), bytes.len() as u32);
        if stream.is_null() {
            return (0, 0, 0);
        }
        let mut bmp: *mut GpBitmap = null_mut();
        let ok = GdipCreateBitmapFromStream(stream, &mut bmp) == Ok && !bmp.is_null();
        // Release our IStream reference (COM IUnknown::Release is vtable slot 2).
        let vtbl = *(stream as *const *const *const c_void);
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        release(stream);
        if !ok {
            return (0, 0, 0);
        }
        let (mut w, mut h) = (0u32, 0u32);
        GdipGetImageWidth(bmp.cast(), &mut w);
        GdipGetImageHeight(bmp.cast(), &mut h);
        (bmp as usize, w, h)
    }
}

fn assets() -> &'static Assets {
    ASSETS.get_or_init(|| {
        let (background, _, _) = decode_bitmap(BACKGROUND_BYTES);
        let (logo, logo_w, logo_h) = decode_bitmap(LOGO_BYTES);
        Assets { background, logo, logo_w, logo_h }
    })
}

struct State {
    choices: Choices,
    tab: Tab,
    hot: Option<usize>,
    /// Last focused/hovered setting on the active settings tab (drives both the
    /// GTA VI white selection bar and the right-hand contextual inspector).
    selected: Option<usize>,
    status: String,
    cache: CacheHealth,
    progress: Option<Progress>,
    /// The Controls tab's keys and mouse settings, as in controls.txt.
    controls: Controls,
    /// A row of the Controls tab waiting for a key.
    capture: Option<Capture>,
    /// What the last change on the Controls tab did.
    controls_note: String,
}

/// A row of the Controls tab waiting for a key or mouse button.
#[derive(Clone, Copy)]
struct Capture {
    /// Of [`CONTROL_ROWS`].
    row: usize,
    /// Which of the row's bindings is next (a stick has four).
    step: usize,
    /// The key is added to the binding's keys, not made its first.
    extra: bool,
    since: Instant,
}

/// A key's up (and its characters) after a key a capture took: not for the
/// window menu.
static SWALLOW_KEY: AtomicBool = AtomicBool::new(false);

static STATE: Mutex<Option<State>> = Mutex::new(None);
static DPI: AtomicU32 = AtomicU32::new(96);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(f)
}

fn px(v: i32) -> i32 {
    v * DPI.load(Ordering::Relaxed) as i32 / 96
}

fn colour(rgb: u32) -> COLORREF {
    (rgb & 0xff) << 16 | rgb & 0xff00 | rgb >> 16
}

fn first_inspectable(tab: Tab) -> Option<usize> {
    WIDGETS.iter().position(|w| {
        w.scope == Scope::Tab(tab) && matches!(w.kind, Kind::Step | Kind::Switch | Kind::Button)
    })
}

/// The texts a [`Kind::Step`] goes through, and which is shown.
fn values(what: What, c: &Choices) -> (Vec<String>, usize) {
    let fixed = |names: &[&str], at: usize| (names.iter().map(|n| (*n).to_owned()).collect(), at);
    match what {
        What::Fsr => fixed(&PROFILES.map(|(_, name)| name), c.fsr),
        What::FsrVersion => fixed(&["FSR 4", "FSR 3.1"], usize::from(!c.fsr4)),
        What::FramegenVersion => fixed(&["FSR 4", "FSR 3.1"], usize::from(c.framegen_3)),
        What::Output => fixed(&OUTPUTS.map(|(_, name)| name), c.output.min(OUTPUTS.len() - 1)),
        What::Console => fixed(&["Xbox Series X", "Xbox Series S"], usize::from(c.series_s)),
        What::Inplace => fixed(&INPLACE_MODES, usize::from(c.inplace.min(2))),
        What::Pad => fixed(&PADS.map(|(_, name)| name), usize::from(c.pad).min(PADS.len() - 1)),
        What::Threads => {
            let cpus = logical_cpus();
            let names: Vec<String> = THREAD_PROFILES
                .iter()
                .enumerate()
                .map(|(i, (_, label))| {
                    let (thin, wide) = threads_for(i, cpus);
                    format!("{label} ({thin} thin \u{00b7} {wide} wide)")
                })
                .collect();
            (names, c.threads.min(THREAD_PROFILES.len() - 1))
        }
        What::Cap => {
            let near = |v: &str| matches!((v.parse::<f64>(), c.cap.parse::<f64>()), (Result::Ok(a), Result::Ok(b)) if (a - b).abs() < 0.05);
            match CAPS.iter().position(|(v, _)| near(v)) {
                Some(at) => fixed(&CAPS.map(|(_, name)| name), at),
                // One the menu in the game was set to.
                None => {
                    let mut all: Vec<String> = CAPS.iter().map(|(_, n)| (*n).to_owned()).collect();
                    let ms = c.cap.parse::<f64>().unwrap_or(0.0);
                    all.push(format!("{:.0} fps", 1000.0 / ms.max(1.0)));
                    let at = all.len() - 1;
                    (all, at)
                }
            }
        }
        _ => (Vec::new(), 0),
    }
}

fn choose(what: What, at: usize, c: &mut Choices) {
    match what {
        What::Fsr => c.fsr = at.min(PROFILES.len() - 1),
        What::FsrVersion => c.fsr4 = at == 0,
        What::FramegenVersion => c.framegen_3 = at == 1,
        What::Output => c.output = at.min(OUTPUTS.len() - 1),
        What::Console => c.series_s = at == 1,
        What::Inplace => c.inplace = at.min(2) as u8,
        What::Pad => c.pad = at.min(PADS.len() - 1) as u8,
        What::Threads => c.threads = at.min(THREAD_PROFILES.len() - 1),
        What::Cap => {
            if let Some((v, _)) = CAPS.get(at) {
                c.cap = (*v).to_owned();
            }
        }
        _ => {}
    }
}

fn switch_of(what: What, c: &mut Choices) -> Option<&mut bool> {
    Some(match what {
        What::Framegen => &mut c.framegen,
        What::Borderless => &mut c.borderless,
        What::RayTracing => &mut c.ray_tracing,
        What::Fast => &mut c.fast,
        What::Stream => &mut c.stream,
        What::Soft => &mut c.soft,
        What::Log => &mut c.log,
        What::GpuOpt => &mut c.gpu_opt,
        What::Prepare => &mut c.prepare,
        What::SkipIntro => &mut c.skip_intro,
        _ => return None,
    })
}

/// Whether it can be used: some need the upscaler, some nothing running
/// (except `Play`, which acts as `CANCEL` while a build/warm progress job runs).
fn usable(what: What, c: &Choices, has_progress: bool) -> bool {
    match what {
        What::Fsr => !c.series_s,
        What::FsrVersion | What::Framegen | What::Output => !c.series_s && c.fsr != 0,
        What::FramegenVersion => !c.series_s && c.fsr != 0 && c.framegen,
        What::Threads => c.fast,
        What::Play => !BUSY.load(Ordering::Acquire) || has_progress,
        What::Shaders | What::Warm | What::WarmAll => !BUSY.load(Ordering::Acquire),
        _ => true,
    }
}

fn cache_summary(health: CacheHealth) -> (String, u32) {
    match health {
        CacheHealth::Checking => ("Checking cache...".into(), SUBTEXT),
        CacheHealth::Cold => ("Cache empty — run Translate, then Warm Used".into(), AMBER),
        CacheHealth::NeedsWork(c) => match (!c.shaders_fresh, c.used_missing > 0) {
            (true, true) => (
                format!(
                    "Rebuild needed: shaders stale  \u{00b7}  {} used pipelines to warm",
                    fmt_num(c.used_missing)
                ),
                AMBER,
            ),
            (true, false) => ("Shaders out of date for current settings".into(), AMBER),
            (false, true) => (
                format!(
                    "{} of {} used pipelines need warming",
                    fmt_num(c.used_missing),
                    fmt_num(c.used_total)
                ),
                AMBER,
            ),
            (false, false) => ("Up to date".into(), TEAL),
        },
        CacheHealth::Warm(c) => {
            if c.used_total > 0 {
                (format!("Up to date  \u{00b7}  {} used pipelines warm", fmt_num(c.used_total)), TEAL)
            } else {
                (format!("Shaders up to date ({})", fmt_num(c.shaders_count)), TEAL)
            }
        }
    }
}

fn short_profile_summary(c: &Choices) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(if c.series_s { "SERIES S".into() } else { "SERIES X".into() });
    let fsr_on = c.fsr != 0 && !c.series_s;
    if !fsr_on {
        parts.push("NATIVE UPSCALER".into());
    } else {
        let ver = if c.fsr4 { "FSR 4" } else { "FSR 3.1" };
        let tier = match c.fsr {
            1 => "QUALITY",
            2 => "BALANCED",
            _ => "PERFORMANCE",
        };
        parts.push(format!("{ver} {tier}"));
    }
    if c.framegen && fsr_on {
        parts.push(if c.framegen_3 { "FG 3.1".into() } else { "FRAME GEN".into() });
    }
    let (caps, cap_i) = values(What::Cap, c);
    if let Some(cap) = caps.get(cap_i) {
        parts.push(cap.to_ascii_uppercase());
    }
    if c.ray_tracing {
        parts.push("RT".into());
    }
    parts.push(if c.safe() { "SAFE MODE".into() } else { "FAST".into() });
    parts.join("  \u{00b7}  ")
}

/// The shapes and text of one painting pass.
struct Canvas {
    graphics: *mut GpGraphics,
    dc: HDC,
}

impl Canvas {
    fn path(&self, at: [i32; 4], radius: i32, f: impl FnOnce(*mut GpPath)) {
        let [x, y, w, h] = at.map(|v| px(v) as f32);
        let r = (px(radius) as f32).min(w / 2.0).min(h / 2.0);
        let mut path = null_mut();
        // SAFETY: a path of ours, closed, used and released.
        unsafe {
            GdipCreatePath(FillModeAlternate, &mut path);
            if r <= 0.5 {
                let rect = RectF { X: x, Y: y, Width: w, Height: h };
                GdipAddPathRectangle(path, rect.X, rect.Y, rect.Width, rect.Height);
            } else {
                let d = r * 2.0;
                GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
                GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
                GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
                GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
                GdipClosePathFigure(path);
            }
            f(path);
            GdipDeletePath(path);
        }
    }

    fn fill_rect_argb(&self, at: [i32; 4], argb: u32) {
        let [x, y, w, h] = at.map(|v| px(v) as f32);
        let mut brush = null_mut();
        // SAFETY: a brush of ours on a live canvas.
        unsafe {
            GdipCreateSolidFill(argb, &mut brush);
            GdipFillRectangle(self.graphics, brush.cast(), x, y, w, h);
            GdipDeleteBrush(brush.cast());
        }
    }

    fn round_argb(&self, at: [i32; 4], radius: i32, argb: u32) {
        self.path(at, radius, |path| {
            let mut brush = null_mut();
            // SAFETY: a brush of ours on a live canvas.
            unsafe {
                GdipCreateSolidFill(argb, &mut brush);
                GdipFillPath(self.graphics, brush.cast(), path);
                GdipDeleteBrush(brush.cast());
            }
        });
    }

    fn stroke_round_argb(&self, at: [i32; 4], radius: i32, width: f32, argb: u32) {
        self.path(at, radius, |path| {
            let mut pen = null_mut();
            // SAFETY: a pen of ours on a live canvas.
            unsafe {
                GdipCreatePen1(argb, width * DPI.load(Ordering::Relaxed) as f32 / 96.0, UnitPixel, &mut pen);
                GdipDrawPath(self.graphics, pen, path);
                GdipDeletePen(pen);
            }
        });
    }

    fn line_argb(&self, x1: i32, y1: i32, x2: i32, y2: i32, width: f32, argb: u32) {
        let mut pen = null_mut();
        // SAFETY: a pen of ours on a live canvas.
        unsafe {
            GdipCreatePen1(argb, width * DPI.load(Ordering::Relaxed) as f32 / 96.0, UnitPixel, &mut pen);
            GdipDrawLine(self.graphics, pen, px(x1) as f32, px(y1) as f32, px(x2) as f32, px(y2) as f32);
            GdipDeletePen(pen);
        }
    }

    fn gradient_h_argb(&self, at: [i32; 4], radius: i32, left: u32, right: u32) {
        self.path(at, radius, |path| {
            let [x, y, w, _] = at.map(|v| px(v) as f32);
            let (from, to) = (PointF { X: x - 0.5, Y: y }, PointF { X: x + w + 0.5, Y: y });
            let mut brush = null_mut();
            // SAFETY: a brush of ours on a live canvas.
            unsafe {
                GdipCreateLineBrush(&from, &to, left, right, WrapModeTileFlipXY, &mut brush);
                GdipFillPath(self.graphics, brush.cast(), path);
                GdipDeleteBrush(brush.cast());
            }
        });
    }

    fn gradient_v_argb(&self, at: [i32; 4], top: u32, bottom: u32) {
        let [x, y, w, h] = at.map(|v| px(v) as f32);
        let (from, to) = (PointF { X: x, Y: y - 0.5 }, PointF { X: x, Y: y + h + 0.5 });
        let mut brush = null_mut();
        // SAFETY: a brush of ours on a live canvas.
        unsafe {
            GdipCreateLineBrush(&from, &to, top, bottom, WrapModeTileFlipXY, &mut brush);
            GdipFillRectangle(self.graphics, brush.cast(), x, y, w, h);
            GdipDeleteBrush(brush.cast());
        }
    }

    fn gradient_diag_argb(&self, at: [i32; 4], tl: u32, br: u32) {
        let [x, y, w, h] = at.map(|v| px(v) as f32);
        let (from, to) = (PointF { X: x, Y: y }, PointF { X: x + w, Y: y + h });
        let mut brush = null_mut();
        // SAFETY: a brush of ours on a live canvas.
        unsafe {
            GdipCreateLineBrush(&from, &to, tl, br, WrapModeTileFlipXY, &mut brush);
            GdipFillRectangle(self.graphics, brush.cast(), x, y, w, h);
            GdipDeleteBrush(brush.cast());
        }
    }

    /// Signature GTA VI 4-stop white-to-lavender horizontal highlight bar.
    fn selection_bar(&self, at: [i32; 4]) {
        let [x, y, w, h] = at.map(|v| px(v) as f32);
        let (from, to) = (PointF { X: x - 0.5, Y: y }, PointF { X: x + w + 0.5, Y: y });
        let stops: [u32; 4] = [0xfcffffff, 0xf8ffffff, 0xa8eee0f2, 0x7cdec6e4];
        let pos: [f32; 4] = [0.0, 0.56, 0.78, 1.0];
        let mut brush = null_mut();
        // SAFETY: valid 4-stop preset blend on a live GDI+ linear gradient brush.
        unsafe {
            GdipCreateLineBrush(&from, &to, stops[0], stops[3], WrapModeTileFlipXY, &mut brush);
            GdipSetLinePresetBlend(brush, stops.as_ptr(), pos.as_ptr(), stops.len() as i32);
            GdipFillRectangle(self.graphics, brush.cast(), x, y, w, h);
            GdipDeleteBrush(brush.cast());
        }
        self.stroke_round_argb(at, 0, 1.0, 0x70ffffff);
    }

    /// Soft radial dusk-plum backdrop glow behind the centered logo on Home.
    fn radial_glow(&self, cx: i32, cy: i32, rx: i32, ry: i32, center_argb: u32) {
        let (cx, cy, rx, ry) = (px(cx) as f32, px(cy) as f32, px(rx) as f32, px(ry) as f32);
        let mut path = null_mut();
        let mut brush = null_mut();
        // SAFETY: path + path-gradient brush created, drawn, and deleted here.
        unsafe {
            GdipCreatePath(FillModeAlternate, &mut path);
            GdipAddPathEllipse(path, cx - rx, cy - ry, rx * 2.0, ry * 2.0);
            if GdipCreatePathGradientFromPath(path, &mut brush) == Ok && !brush.is_null() {
                GdipSetPathGradientCenterColor(brush, center_argb);
                let surround = [0x00180e28u32];
                let mut count = 1i32;
                GdipSetPathGradientSurroundColorsWithCount(brush, surround.as_ptr(), &mut count);
                GdipFillPath(self.graphics, brush.cast(), path);
                GdipDeleteBrush(brush.cast());
            }
            GdipDeletePath(path);
        }
    }

    fn circle_argb(&self, cx: i32, cy: i32, r: i32, argb: u32) {
        let (cx, cy, r) = (px(cx) as f32, px(cy) as f32, px(r) as f32);
        let mut brush = null_mut();
        // SAFETY: a brush of ours on a live canvas.
        unsafe {
            GdipCreateSolidFill(argb, &mut brush);
            GdipFillEllipse(self.graphics, brush.cast(), cx - r, cy - r, r * 2.0, r * 2.0);
            GdipDeleteBrush(brush.cast());
        }
    }

    fn ring_argb(&self, cx: i32, cy: i32, r: i32, width: f32, argb: u32) {
        let (cx, cy, r) = (px(cx) as f32, px(cy) as f32, px(r) as f32);
        let mut pen = null_mut();
        // SAFETY: a pen of ours on a live canvas.
        unsafe {
            GdipCreatePen1(argb, width * DPI.load(Ordering::Relaxed) as f32 / 96.0, UnitPixel, &mut pen);
            GdipDrawEllipse(self.graphics, pen, cx - r, cy - r, r * 2.0, r * 2.0);
            GdipDeletePen(pen);
        }
    }

    /// A smooth closed shape through `pts` (logical), filled from `top` to
    /// `bottom` and outlined with `stroke`.
    fn curve_argb(&self, pts: &[(f32, f32)], top: u32, bottom: u32, stroke: u32) {
        let scale = DPI.load(Ordering::Relaxed) as f32 / 96.0;
        let poly: Vec<PointF> = pts.iter().map(|&(x, y)| PointF { X: x * scale, Y: y * scale }).collect();
        let (y0, y1) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
        let (from, to) = (PointF { X: 0.0, Y: y0 * scale - 0.5 }, PointF { X: 0.0, Y: y1 * scale + 0.5 });
        let mut path = null_mut();
        let mut brush = null_mut();
        let mut pen = null_mut();
        // SAFETY: a path, brush and pen of ours on a live canvas, released here.
        unsafe {
            GdipCreatePath(FillModeAlternate, &mut path);
            GdipAddPathClosedCurve2(path, poly.as_ptr(), poly.len() as i32, 0.5);
            GdipCreateLineBrush(&from, &to, top, bottom, WrapModeTileFlipXY, &mut brush);
            GdipFillPath(self.graphics, brush.cast(), path);
            GdipDeleteBrush(brush.cast());
            GdipCreatePen1(stroke, 1.5 * scale, UnitPixel, &mut pen);
            GdipDrawPath(self.graphics, pen, path);
            GdipDeletePen(pen);
            GdipDeletePath(path);
        }
    }

    fn triangle_argb(&self, pts: [(f32, f32); 3], argb: u32) {
        let scale = DPI.load(Ordering::Relaxed) as f32 / 96.0;
        let poly = pts.map(|(x, y)| PointF { X: x * scale, Y: y * scale });
        let mut brush = null_mut();
        // SAFETY: 3-point polygon on a live canvas.
        unsafe {
            GdipCreateSolidFill(argb, &mut brush);
            GdipFillPolygon(self.graphics, brush.cast(), poly.as_ptr(), 3, FillModeAlternate);
            GdipDeleteBrush(brush.cast());
        }
    }

    /// Draws the signature GTA VI hollow rose-pink `VI` monogram in the top-left.
    fn draw_vi_monogram(&self, x: f32, y: f32, h: f32, argb: u32) {
        let s = DPI.load(Ordering::Relaxed) as f32 / 96.0;
        let p = |dx: f32, dy: f32| PointF { X: (x + dx * h) * s, Y: (y + dy * h) * s };
        let v_pts = [
            p(0.00, 0.00),
            p(0.28, 0.00),
            p(0.47, 0.56),
            p(0.66, 0.00),
            p(0.94, 0.00),
            p(0.56, 1.00),
            p(0.38, 1.00),
        ];
        let i_pts = [p(1.04, 0.00), p(1.30, 0.00), p(1.30, 1.00), p(1.04, 1.00)];
        let mut pen = null_mut();
        // SAFETY: vector polygon outlines drawn and released here.
        unsafe {
            GdipCreatePen1(argb, 1.35 * s, UnitPixel, &mut pen);
            GdipDrawPolygon(self.graphics, pen, v_pts.as_ptr(), v_pts.len() as i32);
            GdipDrawPolygon(self.graphics, pen, i_pts.as_ptr(), i_pts.len() as i32);
            GdipDeletePen(pen);
        }
    }

    fn image(&self, bitmap: usize, at: [i32; 4]) {
        if bitmap == 0 {
            return;
        }
        let [x, y, w, h] = at.map(px);
        // SAFETY: valid process-lifetime GpBitmap drawn onto a live GpGraphics.
        unsafe {
            GdipDrawImageRectI(self.graphics, bitmap as *mut GpImage, x, y, w, h);
        }
    }

    fn text(&self, text: &str, at: [i32; 4], size: i32, weight: i32, rgb: u32, format: DRAW_TEXT_FORMAT) {
        let [x, y, w, h] = at.map(px);
        let mut rect = RECT { left: x, top: y, right: x + w, bottom: y + h };
        let mut line = wide(text);
        line.pop();
        // SAFETY: a font of ours, restored and deleted; `line` has `line.len()` UTF-16 units.
        unsafe {
            let font = CreateFontW(-px(size), 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            let old = SelectObject(self.dc, font);
            SetTextColor(self.dc, colour(rgb));
            DrawTextW(self.dc, line.as_mut_ptr(), line.len() as i32, &mut rect, format | DT_NOPREFIX);
            SelectObject(self.dc, old);
            DeleteObject(font);
        }
    }

    /// How wide [`Canvas::text`] draws `text` on one line (logical pixels).
    fn text_width(&self, text: &str, size: i32, weight: i32) -> i32 {
        let mut rect = RECT::default();
        let mut line = wide(text);
        line.pop();
        // SAFETY: as in `text`; only measured.
        unsafe {
            let font = CreateFontW(-px(size), 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            let old = SelectObject(self.dc, font);
            DrawTextW(self.dc, line.as_mut_ptr(), line.len() as i32, &mut rect, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
            SelectObject(self.dc, old);
            DeleteObject(font);
        }
        (rect.right - rect.left) * 96 / DPI.load(Ordering::Relaxed) as i32
    }
}

const LINE: DRAW_TEXT_FORMAT = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;

fn tab_of(what: What) -> Option<Tab> {
    match what {
        What::TabHome => Some(Tab::Home),
        What::TabGraphics => Some(Tab::Graphics),
        What::TabPerformance => Some(Tab::Performance),
        What::TabControls => Some(Tab::Controls),
        What::TabPlayStation => Some(Tab::PlayStation),
        What::TabTools => Some(Tab::Tools),
        _ => None,
    }
}

fn draw_top_bar(c: &Canvas, s: &State) {
    c.fill_rect_argb([0, 0, WIDTH, TOP_H], TOP_BAR_ARGB);
    c.line_argb(0, TOP_H, WIDTH, TOP_H, 1.0, HAIRLINE_ARGB);

    // Top-left signature hollow rose-pink VI monogram + wordmark.
    c.draw_vi_monogram(22.0, 15.0, 22.0, 0xee00_0000 | ROSE);
    c.text("ReVIctory", [62, 12, 78, 28], 15, 700, INK, LINE);
    c.text(concat!("v", env!("CARGO_PKG_VERSION")), [140, 14, 60, 26], 11, 400, FAINT, LINE);

    // Top-bar widgets (GTA VI tab strip and window controls).
    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Global || w.at[1] >= TOP_H {
            continue;
        }
        let hot = s.hot == Some(n);
        match w.kind {
            Kind::Tab => {
                let selected = tab_of(w.what) == Some(s.tab);
                if selected {
                    c.round_argb(w.at, 2, 0xffffffff);
                    c.text(w.label, w.at, 12, 700, INK_DARK, LINE | DT_CENTER);
                } else {
                    c.fill_rect_argb(w.at, if hot { 0x34ffffff } else { 0x16ffffff });
                    c.text(w.label, w.at, 12, 600, if hot { 0xffffff } else { SUBTEXT }, LINE | DT_CENTER);
                }
            }
            Kind::WinBtn => {
                let bg = if !hot {
                    0x00000000
                } else if w.what == What::Close {
                    0xe800_0000 | CLOSE_HOT
                } else {
                    0x28ffffff
                };
                if bg != 0 {
                    c.round_argb(w.at, 3, bg);
                }
                c.text(w.label, w.at, 13, 600, if hot { 0xffffff } else { SUBTEXT }, LINE | DT_CENTER);
            }
            _ => {}
        }
    }
}

fn draw_home(c: &Canvas, s: &State, a: &Assets) {
    // Subtle top and bottom atmospheric dusk-plum vignettes so chrome and dock blend smoothly.
    c.gradient_v_argb([0, TOP_H, WIDTH, 68], 0x62140c20, 0x00140c20);
    c.gradient_v_argb([0, BOTTOM_Y - 96, WIDTH, 96], 0x00140c20, 0x94140c20);

    // Centered GTA VI-styled ReVIctory logo over the Vice City waterfront.
    let (draw_w, draw_h) = if a.logo_w > 0 && a.logo_h > 0 {
        let w = 532i32;
        let h = ((a.logo_h as f64 * w as f64) / a.logo_w as f64).round() as i32;
        (w, h)
    } else {
        (532, 312)
    };
    let lx = (WIDTH - draw_w) / 2;
    let ly = TOP_H + (BOTTOM_Y - TOP_H - draw_h) / 2 - 26;

    // Gentle dusk-plum depth halo so the white block lettering and gold border pop off the sky.
    c.radial_glow(WIDTH / 2, ly + draw_h / 2 + 8, draw_w / 2 + 56, draw_h / 2 + 34, 0x481a0e2c);
    c.image(a.logo, [lx, ly, draw_w, draw_h]);

    // Sleek floating launch-profile pill below the logo.
    if let Some((n, pill)) = WIDGETS.iter().enumerate().find(|(_, w)| w.what == What::HomeSummary) {
        let hot = s.hot == Some(n);
        let missing_exe = !Path::new(&s.choices.exe).is_file();
        let bg = if hot { 0xdc241638 } else { 0xc6180f28 };
        let border = if missing_exe {
            0x9000_0000 | AMBER
        } else if hot {
            0xa800_0000 | ROSE
        } else {
            BORDER_CRISP_ARGB
        };
        c.round_argb(pill.at, 4, bg);
        c.stroke_round_argb(pill.at, 4, 1.0, border);
        // Thin signature rose or amber accent bar on the left edge of the pill.
        c.fill_rect_argb(
            [pill.at[0] + 1, pill.at[1] + 5, 3, pill.at[3] - 10],
            0xff00_0000 | if missing_exe { AMBER } else { ROSE_BRIGHT },
        );
        let text = if missing_exe {
            "SELECT GAME_SCARLETT_MASTER.EXE TO PLAY  \u{00b7}  CLICK TO BROWSE".to_owned()
        } else {
            short_profile_summary(&s.choices)
        };
        c.text(&text, [pill.at[0] + 14, pill.at[1], pill.at[2] - 28, pill.at[3]], 12, 600, if missing_exe { AMBER } else { INK }, LINE | DT_CENTER);
    }
}

fn draw_inspector(c: &Canvas, s: &State, active_idx: Option<usize>) {
    // Vertical GTA VI divider rule between left list and right inspector.
    c.line_argb(708, TOP_H + 22, 708, BOTTOM_Y - 24, 1.0, HAIRLINE_ARGB);

    let x = 734;
    let w = WIDTH - x - 42;
    let y = TOP_H + 24;

    let Some(wgt) = active_idx.and_then(|i| WIDGETS.get(i)) else {
        return;
    };

    // Uppercase setting heading + signature fading rose-pink rule (exact match to GTA VI Settings).
    c.text(&wgt.label.to_ascii_uppercase(), [x, y, w, 26], 16, 700, INK, LINE);
    c.gradient_h_argb([x, y + 30, w, 2], 0, 0xff00_0000 | ROSE_TOGGLE, ROSE_TOGGLE);

    // Description body.
    c.text(wgt.help, [x, y + 44, w, 120], 13, 400, SUBTEXT, DT_WORDBREAK);

    // Contextual metadata block underneath a subtle hairline.
    let my = y + 178;
    c.line_argb(x, my, x + w, my, 1.0, HAIRLINE_ARGB);

    let mut meta: Vec<(&str, String, u32)> = Vec::new();
    match wgt.what {
        What::Fsr | What::FsrVersion | What::Framegen => {
            if s.choices.series_s {
                meta.push(("REQUIRES", "Xbox Series X mode".into(), AMBER));
            } else {
                meta.push(("IN-GAME SYNC", "Shared with F1 menu".into(), ROSE));
            }
        }
        What::Cap => {
            meta.push(("IN-GAME SYNC", "Shared with F1 menu".into(), ROSE));
        }
        What::FramegenVersion => {
            if s.choices.series_s {
                meta.push(("REQUIRES", "Xbox Series X mode".into(), AMBER));
            } else {
                meta.push(("REQUIRES", "FSR + Frame generation".into(), SUBTEXT));
            }
        }
        What::Output => {
            if s.choices.series_s {
                meta.push(("REQUIRES", "Xbox Series X mode".into(), AMBER));
            } else if s.choices.fsr == 0 {
                meta.push(("REQUIRES", "The FSR upscaler".into(), SUBTEXT));
            } else {
                meta.push(("SWAP CHAIN", OUTPUTS.get(s.choices.output).map_or(OUTPUTS[0].0, |(k, _)| *k).into(), TEAL));
            }
        }
        What::Fast | What::Stream | What::Soft | What::GpuOpt | What::Safe | What::Defaults => {
            let mode = if s.choices.safe() { ("SAFE MODE", AMBER) } else { ("FAST MODE", TEAL) };
            meta.push(("RENDERER MODE", mode.0.into(), mode.1));
            if wgt.what == What::GpuOpt && s.choices.gpu_opt && !matches!(s.cache, CacheHealth::Warm(_)) {
                meta.push(("CACHE", "Needs Translate + Warm".into(), AMBER));
            }
        }
        What::Inplace => {
            meta.push(("MEMORY IMPACT", if s.choices.inplace > 0 { "Pins up to 4 GiB RAM".into() } else { "No extra RAM pinned".into() }, if s.choices.inplace > 0 { AMBER } else { SUBTEXT }));
            meta.push(("SHADER CACHE", "No rebuild needed".into(), TEAL));
        }
        What::Threads => {
            let cpus = logical_cpus();
            let (thin, wide) = thread_counts(s.choices.threads);
            meta.push(("DETECTED CPUS", format!("{cpus} logical threads"), SUBTEXT));
            meta.push(("ACTIVE POOL", if s.choices.fast { format!("{thin} thin \u{00b7} {wide} wide") } else { "Safe mode (default)".into() }, if s.choices.fast { TEAL } else { DIM }));
        }
        What::SkipIntro => {
            meta.push(("SCOPE", "Startup intro only (4K)".into(), TEAL));
            meta.push(("CUTSCENES", "Preserved".into(), SUBTEXT));
        }
        What::Browse | What::Prepare | What::Shaders | What::Warm | What::WarmAll | What::ToolsLogs => {
            let found = Path::new(&s.choices.exe).is_file();
            meta.push(("GAME BINARY", if found { "Located".into() } else { "Not selected".into() }, if found { TEAL } else { AMBER }));
            match s.cache {
                CacheHealth::Checking => {
                    meta.push(("SHADERS", "Checking...".into(), SUBTEXT));
                }
                CacheHealth::Cold => {
                    meta.push(("SHADERS", "Not translated".into(), AMBER));
                    meta.push(("USED PIPELINES", "None recorded".into(), DIM));
                }
                CacheHealth::NeedsWork(c) | CacheHealth::Warm(c) => {
                    let (sh_lbl, sh_col) = if c.shaders_fresh {
                        (format!("Up to date ({})", fmt_num(c.shaders_count)), TEAL)
                    } else if c.shaders_any {
                        ("Rebuild needed".into(), AMBER)
                    } else {
                        ("Not translated".into(), AMBER)
                    };
                    meta.push(("SHADERS", sh_lbl, sh_col));
                    let (pl_lbl, pl_col) = if c.used_total == 0 {
                        ("None recorded yet".into(), DIM)
                    } else if c.used_missing > 0 {
                        (format!("{} to warm / {}", fmt_num(c.used_missing), fmt_num(c.used_total)), AMBER)
                    } else {
                        (format!("{} / {} warm", fmt_num(c.used_total), fmt_num(c.used_total)), TEAL)
                    };
                    meta.push(("USED PIPELINES", pl_lbl, pl_col));
                }
            }
        }
        _ => {}
    }

    if wgt.kind == Kind::Step {
        let (all, at) = values(wgt.what, &s.choices);
        if let Some(cur) = all.get(at) {
            meta.push(("CURRENT", cur.clone(), INK));
        }
    } else if wgt.kind == Kind::Switch {
        let mut copy = s.choices.clone();
        let on = switch_of(wgt.what, &mut copy).is_some_and(|b| *b);
        meta.push(("STATE", if on { "Enabled".into() } else { "Disabled".into() }, if on { ROSE } else { DIM }));
    }

    let mut ry = my + 14;
    for (k, v, col) in meta {
        c.text(k, [x, ry, 130, 22], 11, 600, DIM, LINE);
        c.text(&v, [x + 130, ry, w - 130, 22], 12, 600, col, LINE | DT_RIGHT);
        ry += 26;
    }

    // Compact hint footer in the inspector, tailored per tab.
    let footer_hint = match s.tab {
        Tab::Graphics => "Click a row to toggle or step. Right-click a stepper to step back.",
        Tab::Performance => "Click a row to toggle or step. Right-click a stepper to step back.",
        Tab::Tools => "Enter launches the game  \u{00b7}  Esc returns Home.",
        Tab::Home | Tab::Controls | Tab::PlayStation => "",
    };
    c.text(footer_hint, [x, BOTTOM_Y - 56, w, 34], 11, 400, FAINT, DT_WORDBREAK);
}

fn draw_settings_stage(c: &Canvas, s: &State) {
    // Translucent dusk violet-to-plum GTA VI glass wash over the waterfront art.
    c.gradient_diag_argb([0, TOP_H, WIDTH, BOTTOM_Y - TOP_H], SHELL_TOP_ARGB, SHELL_BOT_ARGB);

    // Section headings & native EDIT frames per tab.
    match s.tab {
        Tab::Graphics => {
            c.text("UPSCALING & FRAME GENERATION", [42, 74, 640, 22], 13, 700, INK, LINE);
            c.text("DISPLAY & CONSOLE", [42, 290, 640, 22], 13, 700, INK, LINE);
        }
        Tab::Performance => {
            c.text("RENDERER & STREAMING", [42, 66, 640, 20], 13, 700, INK, LINE);
            c.text("PRESETS", [42, 368, 640, 20], 13, 700, INK, LINE);
            c.text("LAUNCH OVERRIDES", [42, 442, 640, 20], 13, 700, INK, LINE);
            c.round_argb([42, 466, 640, 34], 3, 0xff00_0000 | FIELD_RGB);
            c.stroke_round_argb([42, 466, 640, 34], 3, 1.0, BORDER_CRISP_ARGB);
            c.text("Semicolon-separated VICTORY_* variables applied over all other settings.", [42, 504, 640, 20], 11, 400, DIM, LINE);
        }
        Tab::Tools => {
            c.text("GAME EXECUTABLE", [42, 74, 640, 22], 13, 700, INK, LINE);
            c.round_argb([42, 106, 518, 40], 3, 0xff00_0000 | FIELD_RGB);
            c.stroke_round_argb([42, 106, 518, 40], 3, 1.0, BORDER_CRISP_ARGB);
            c.text("BEFORE PLAYING", [42, 170, 640, 22], 13, 700, INK, LINE);
            c.text("SHADERS & PIPELINE CACHE", [42, 306, 260, 22], 13, 700, INK, LINE);
            let (summary, scol) = cache_summary(s.cache);
            c.text(&summary, [306, 306, 376, 22], 12, 600, scol, LINE | DT_RIGHT);
            c.text("DIAGNOSTICS", [42, 408, 640, 22], 13, 700, INK, LINE);
        }
        Tab::Home | Tab::Controls | Tab::PlayStation => return,
    }

    // Determine which widget is highlighted (hovered tab widget, else remembered selection).
    let active_idx = s
        .hot
        .filter(|&i| WIDGETS[i].scope == Scope::Tab(s.tab))
        .or_else(|| s.selected.filter(|&i| WIDGETS[i].scope == Scope::Tab(s.tab)))
        .or_else(|| first_inspectable(s.tab));

    let mut choices = s.choices.clone();
    let has_progress = s.progress.is_some();
    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(s.tab) {
            continue;
        }
        let on = usable(w.what, &s.choices, has_progress);
        let highlighted = active_idx == Some(n);
        let hot = on && s.hot == Some(n);
        let [x, y, wide, h] = w.at;

        match w.kind {
            Kind::Step => {
                if highlighted {
                    c.selection_bar(w.at);
                } else {
                    c.line_argb(x, y + h, x + wide, y + h, 1.0, HAIRLINE_ARGB);
                }
                let label_col = if !on {
                    if highlighted { 0x6c5e78 } else { FAINT }
                } else if highlighted {
                    INK_DARK
                } else {
                    INK
                };
                c.text(w.label, [x + 12, y, 210, h], 14, if highlighted { 600 } else { 400 }, label_col, LINE);

                let (all, at) = values(w.what, &s.choices);
                let value = all.get(at).map_or("", String::as_str);
                let count = format!("{} / {}", at + 1, all.len().max(1));

                let val_col = if !on {
                    if highlighted { 0x6c5e78 } else { FAINT }
                } else if highlighted {
                    INK_DARK
                } else {
                    INK
                };
                let idx_col = if highlighted { 0x4b3b5a } else { DIM };
                c.text(value, [x + 216, y, wide - 318, h], 13, 600, val_col, LINE | DT_RIGHT);
                c.text(&count, [x + wide - 96, y, 42, h], 12, 400, idx_col, LINE | DT_RIGHT);
                c.text("\u{2039}", [x + wide - 48, y - 2, 20, h], 19, 600, val_col, LINE | DT_CENTER);
                c.text("\u{203a}", [x + wide - 26, y - 2, 20, h], 19, 600, val_col, LINE | DT_CENTER);
            }
            Kind::Switch => {
                if highlighted {
                    c.selection_bar(w.at);
                } else {
                    c.line_argb(x, y + h, x + wide, y + h, 1.0, HAIRLINE_ARGB);
                }
                let set = switch_of(w.what, &mut choices).is_some_and(|b| *b);
                let label_col = if !on {
                    if highlighted { 0x6c5e78 } else { FAINT }
                } else if highlighted {
                    INK_DARK
                } else {
                    INK
                };
                c.text(w.label, [x + 12, y, wide - 80, h], 14, if highlighted { 600 } else { 400 }, label_col, LINE);

                // Authentic GTA VI pill toggle (rose-pink track when ON, translucent track when OFF).
                let track = [x + wide - 48, y + (h - 18) / 2, 36, 18];
                let track_fill = if set && on {
                    0xff00_0000 | ROSE_TOGGLE
                } else if highlighted {
                    0x583c2648
                } else {
                    0x2effffff
                };
                let track_border = if set && on {
                    0x902e1426
                } else if highlighted {
                    0x902e1c38
                } else {
                    0x70ffffff
                };
                c.round_argb(track, 9, track_fill);
                c.stroke_round_argb(track, 9, 1.0, track_border);
                let knob_cx = if set { track[0] + track[2] - 9 } else { track[0] + 9 };
                c.circle_argb(knob_cx, track[1] + 9, 6, if on { 0xffffffff } else { 0xff8b7ca1 });
            }
            Kind::Button => {
                let needs_action = on
                    && ((w.what == What::Shaders && s.cache.needs_shaders())
                        || (w.what == What::Warm && s.cache.needs_warm()));
                let (fill, border, fg) = if !on {
                    (0x14ffffff, HAIRLINE_SOFT_ARGB, FAINT)
                } else if hot {
                    (0xffffffff, 0xffffffff, INK_DARK)
                } else if needs_action {
                    (0x2800_0000 | AMBER, 0xaa00_0000 | AMBER, AMBER)
                } else {
                    (0x1effffff, BORDER_CRISP_ARGB, INK)
                };
                c.round_argb(w.at, 3, fill);
                c.stroke_round_argb(w.at, 3, 1.0, border);
                c.text(w.label, w.at, 12, 700, fg, LINE | DT_CENTER);
            }
            _ => {}
        }
    }

    draw_inspector(c, s, active_idx);
}

/// How a key is shown on a key cap.
fn shown(vk: u8) -> String {
    match vk {
        0x01 => "LMB".into(),
        0x02 => "RMB".into(),
        0x04 => "MMB".into(),
        0x05 => "MB4".into(),
        0x06 => "MB5".into(),
        0x25 => "\u{2190}".into(),
        0x26 => "\u{2191}".into(),
        0x27 => "\u{2192}".into(),
        0x28 => "\u{2193}".into(),
        _ => ctl::key_name(vk).unwrap_or("?").into(),
    }
}

/// The key caps of a row: each key of a button, or each direction's first
/// key of a stick ("-" for none) as keyboards have them: up, left, down,
/// right (W A S D).
fn row_keys(row: &ControlRow, c: &Controls) -> Vec<String> {
    if row.bindings.len() == 4 {
        [0, 2, 1, 3].iter().map(|&i| c.keys[row.bindings[i]].first().map_or_else(|| "-".into(), |&vk| shown(vk))).collect()
    } else {
        c.keys[row.bindings[0]].iter().map(|&vk| shown(vk)).collect()
    }
}

/// Where a leader line leaves row `r`: its edge toward the pad, at its middle.
fn row_edge(r: usize) -> (i32, i32) {
    let [x, y, w, h] = bind_row(r).at;
    (if r < 9 { x + w } else { x }, y + h / 2)
}

/// An original outline of a pad (no artwork of anyone's): body and grips,
/// bumpers and triggers, sticks, D-pad, four face buttons, View and Menu;
/// leader lines from the rows, the row in use (`lit`) in rose.
fn draw_pad(c: &Canvas, lit: Option<usize>) {
    let (cx, cy) = PAD_CENTER;
    let at = |(dx, dy): (i32, i32)| (cx + dx, cy + dy);
    let part = lit.and_then(|r| CONTROL_ROWS.get(r)).map(|row| row.part);
    let glow = |p: Part| part == Some(p);
    const LIT: u32 = 0xff00_0000 | ROSE_BRIGHT;
    // Triggers, then bumpers, behind the body.
    for (side, trigger_part, bumper_part) in [(-1, Part::LeftTrigger, Part::LeftBumper), (1, Part::RightTrigger, Part::RightBumper)] {
        let trigger = [cx + side * 136 - 32, cy - 150, 64, 34];
        c.round_argb(trigger, 12, if glow(trigger_part) { 0xff4a2448 } else { 0xff2a1c3c });
        let (width, edge) = if glow(trigger_part) { (2.0, LIT) } else { (1.0, 0x66ffffff) };
        c.stroke_round_argb(trigger, 12, width, edge);
        let bumper = [cx + side * 132 - 46, cy - 120, 92, 24];
        c.round_argb(bumper, 10, if glow(bumper_part) { 0xff55294f } else { 0xff352548 });
        let (width, edge) = if glow(bumper_part) { (2.0, LIT) } else { (1.0, 0x80ffffff) };
        c.stroke_round_argb(bumper, 10, width, edge);
    }
    const BODY: [(i32, i32); 26] = [
        (0, -90), (70, -94), (118, -100), (152, -88), (172, -60), (184, -16), (192, 40), (196, 92), (184, 124),
        (156, 130), (132, 108), (108, 74), (76, 58), (0, 58), (-76, 58), (-108, 74), (-132, 108), (-156, 130),
        (-184, 124), (-196, 92), (-192, 40), (-184, -16), (-172, -60), (-152, -88), (-118, -100), (-70, -94),
    ];
    let body = BODY.map(|(dx, dy)| ((cx + dx) as f32, (cy + dy) as f32));
    c.curve_argb(&body, 0xf6402a5a, 0xf6221530, 0xa0ffffff);
    // A faint inner rim.
    let inner = BODY.map(|(dx, dy)| ((cx as f32) + dx as f32 * 0.93, (cy as f32) + dy as f32 * 0.9 - 2.0));
    c.curve_argb(&inner, 0x14ffffff, 0x00ffffff, 0x18ffffff);

    // Leader lines, under the parts they end at; the lit one last, on top,
    // with a dot where it ends.
    let mut order: Vec<usize> = (0..CONTROL_ROWS.len()).filter(|&r| Some(r) != lit).collect();
    order.extend(lit.filter(|&r| r < CONTROL_ROWS.len()));
    for r in order {
        let mut from = row_edge(r);
        let (width, argb) = if lit == Some(r) { (1.6, LIT) } else { (1.0, 0x48ffffff) };
        for (i, &point) in CONTROL_ROWS[r].route.iter().enumerate() {
            // The first point is level with the row.
            let to = if i == 0 { (cx + point.0, from.1) } else { at(point) };
            c.line_argb(from.0, from.1, to.0, to.1, width, argb);
            from = to;
        }
        let dot = if lit == Some(r) { 0xff00_0000 | ROSE_BRIGHT } else { 0x90ffffff };
        c.circle_argb(from.0, from.1, 2, dot);
    }

    // Sticks.
    for ((dx, dy), p) in [((-108, -38), Part::LeftStick), ((58, 18), Part::RightStick)] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 25, 0xff160e22);
        let (width, edge) = if glow(p) { (2.0, LIT) } else { (1.0, 0x70ffffff) };
        c.ring_argb(x, y, 25, width, edge);
        c.circle_argb(x, y, 16, if glow(p) { 0xff57304f } else { 0xff3d2b55 });
        c.ring_argb(x, y, 16, 1.0, 0x50ffffff);
        c.ring_argb(x, y, 10, 1.0, 0x24ffffff);
    }
    // D-pad: the arm in use lit.
    let (x, y) = at((-58, 18));
    c.circle_argb(x, y, 27, 0x50000000);
    c.round_argb([x - 24, y - 8, 48, 16], 3, 0xff4a3862);
    c.round_argb([x - 8, y - 24, 16, 48], 3, 0xff4a3862);
    let (xf, yf) = (x as f32, y as f32);
    for ((dx, dy), p) in [((0, -1), Part::PadUp), ((0, 1), Part::PadDown), ((-1, 0), Part::PadLeft), ((1, 0), Part::PadRight)] {
        if glow(p) {
            c.round_argb([x + dx * 16 - 8, y + dy * 16 - 8, 16, 16], 3, 0xff00_0000 | ROSE_BRIGHT);
        }
        let (dx, dy) = (dx as f32, dy as f32);
        let (tx, ty) = (xf + dx * 17.0, yf + dy * 17.0);
        let (px_, py_) = (dy, -dx);
        let tip = (tx + dx * 4.0, ty + dy * 4.0);
        let arrow = if glow(p) { 0xffffffff } else { 0xa0ffffff };
        c.triangle_argb([tip, (tx + px_ * 4.0, ty + py_ * 4.0), (tx - px_ * 4.0, ty - py_ * 4.0)], arrow);
    }
    // Face buttons, each in a colour of ours.
    for (label, (dx, dy), rgb, p) in [
        ("Y", (108, -54), AMBER, Part::FaceY),
        ("X", (84, -30), ORANGE, Part::FaceX),
        ("B", (132, -30), ROSE_BRIGHT, Part::FaceB),
        ("A", (108, -6), TEAL, Part::FaceA),
    ] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 11, 0xff1c1228);
        c.circle_argb(x, y, 11, if glow(p) { 0x7000_0000 | rgb } else { 0x3000_0000 | rgb });
        c.ring_argb(x, y, 11, 1.4, 0xd000_0000 | rgb);
        if glow(p) {
            c.ring_argb(x, y, 15, 2.0, LIT);
        }
        c.text(label, [x - 11, y - 11, 22, 22], 11, 700, if glow(p) { INK } else { rgb }, LINE | DT_CENTER);
    }
    // View and Menu, and the middle button with our monogram.
    for (dx, p) in [(-28, Part::View), (28, Part::Menu)] {
        let (x, y) = at((dx, -56));
        let key = [x - 9, y - 6, 18, 12];
        c.round_argb(key, 5, if glow(p) { 0xff00_0000 | ROSE_BRIGHT } else { 0xff2a1c3c });
        c.stroke_round_argb(key, 5, 1.0, if glow(p) { LIT } else { 0x80ffffff });
    }
    let (x, y) = at((0, -78));
    c.circle_argb(x, y, 13, 0xff1c1228);
    c.ring_argb(x, y, 13, 1.4, 0xc000_0000 | ROSE);
    c.draw_vi_monogram(x as f32 - 6.5, y as f32 - 5.0, 10.0, 0xee00_0000 | ROSE);
}

fn capture_prompt(k: &Capture) -> String {
    let row = &CONTROL_ROWS[k.row];
    let what = if row.bindings.len() == 4 {
        format!("{} {} ({}/4)", row.action.to_ascii_uppercase(), DIRECTIONS[k.step.min(3)], k.step + 1)
    } else {
        format!("{} ({})", row.action.to_ascii_uppercase(), row.tag)
    };
    let how = if k.extra { "press a key or mouse button to add" } else { "press a key or mouse button" };
    format!("{what}: {how}  \u{00b7}  Esc cancels  \u{00b7}  Delete keeps only the first key")
}

fn draw_controls_stage(c: &Canvas, s: &State) {
    c.gradient_diag_argb([0, TOP_H, WIDTH, BOTTOM_Y - TOP_H], SHELL_TOP_ARGB, SHELL_BOT_ARGB);
    c.text("KEYBOARD & MOUSE", [30, 64, 400, 22], 13, 700, INK, LINE);
    c.text("The game's pad on the keyboard and mouse, beside any controller.", [430, 64, 692, 22], 11, 400, DIM, LINE | DT_RIGHT);

    let capture_row = s.capture.map(|k| k.row);
    let hot_row = s.hot.and_then(|n| match WIDGETS[n].what {
        What::Bind(r) => Some(usize::from(r)),
        _ => None,
    });
    draw_pad(c, capture_row.or(hot_row));

    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(Tab::Controls) {
            continue;
        }
        let hot = s.hot == Some(n);
        let [x, y, wide, h] = w.at;
        match w.what {
            What::Bind(r) => {
                let r = usize::from(r);
                let row = &CONTROL_ROWS[r];
                let capturing = capture_row == Some(r);
                let fill = if capturing { 0x3800_0000 | ROSE } else if hot { 0x2affffff } else { 0x14ffffff };
                let border = if capturing { 0xd000_0000 | ROSE_BRIGHT } else if hot { 0x66ffffff } else { HAIRLINE_SOFT_ARGB };
                c.round_argb(w.at, 3, fill);
                c.stroke_round_argb(w.at, 3, 1.0, border);
                let chip = [x + 6, y + 6, 58, h - 12];
                c.round_argb(chip, 3, 0x2800_0000 | ROSE);
                c.text(row.tag, chip, 10, 700, ROSE_TOGGLE, LINE | DT_CENTER);
                c.text(row.action, [x + 72, y, 130, h], 13, 600, INK, LINE);
                let label_end = x + 72 + c.text_width(row.action, 13, 600) + 10;
                let right = x + wide - 6;
                if capturing {
                    let k = s.capture.as_ref().map_or(0, |k| k.step);
                    let prompt = if row.bindings.len() == 4 {
                        format!("{}  ({}/4)", DIRECTIONS[k.min(3)], k + 1)
                    } else {
                        "PRESS A KEY".into()
                    };
                    c.text(&prompt, [label_end, y, right - label_end, h], 11, 700, ROSE_BRIGHT, LINE | DT_RIGHT);
                    continue;
                }
                let names = row_keys(row, &s.controls);
                if names.is_empty() {
                    c.text("UNBOUND", [label_end, y, right - label_end, h], 11, 700, AMBER, LINE | DT_RIGHT);
                    continue;
                }
                // Key caps from the right, as many as fit.
                let mut cx = right;
                let widths: Vec<i32> = names.iter().map(|n| (c.text_width(n, 11, 700) + 14).max(24)).collect();
                for (name, cw) in names.iter().zip(&widths).rev() {
                    if cx - cw < label_end {
                        break;
                    }
                    cx -= cw;
                    let cap = [cx, y + 5, *cw, h - 10];
                    let mouse = name.ends_with("MB") || name.starts_with("MB");
                    c.round_argb(cap, 4, if mouse { 0x2a00_0000 | ROSE } else { 0x2cffffff });
                    c.stroke_round_argb(cap, 4, 1.0, if mouse { 0x9000_0000 | ROSE } else { 0x70ffffff });
                    c.line_argb(cap[0] + 3, cap[1] + cap[3] - 1, cap[0] + cap[2] - 3, cap[1] + cap[3] - 1, 1.0, 0x30ffffff);
                    c.text(name, cap, 11, 700, INK, LINE | DT_CENTER);
                    cx -= 5;
                }
            }
            What::MouseSens => {
                c.round_argb(w.at, 3, if hot { 0x2affffff } else { 0x14ffffff });
                c.stroke_round_argb(w.at, 3, 1.0, if hot { 0x66ffffff } else { HAIRLINE_SOFT_ARGB });
                c.text(w.label, [x + 12, y, 180, h], 13, 600, INK, LINE);
                let value = format!("{:.2}", s.controls.mouse_sens);
                c.text(&value, [x + wide - 120, y, 66, h], 13, 700, INK, LINE | DT_RIGHT);
                c.text("\u{2039}", [x + wide - 48, y - 2, 20, h], 19, 600, INK, LINE | DT_CENTER);
                c.text("\u{203a}", [x + wide - 26, y - 2, 20, h], 19, 600, INK, LINE | DT_CENTER);
            }
            What::InvertY | What::MouseLook => {
                let set = if w.what == What::InvertY { s.controls.invert_y } else { s.controls.mouse_look };
                c.round_argb(w.at, 3, if hot { 0x2affffff } else { 0x14ffffff });
                c.stroke_round_argb(w.at, 3, 1.0, if hot { 0x66ffffff } else { HAIRLINE_SOFT_ARGB });
                c.text(w.label, [x + 12, y, wide - 70, h], 13, 600, INK, LINE);
                let track = [x + wide - 48, y + (h - 18) / 2, 36, 18];
                c.round_argb(track, 9, if set { 0xff00_0000 | ROSE_TOGGLE } else { 0x2effffff });
                c.stroke_round_argb(track, 9, 1.0, if set { 0x902e1426 } else { 0x70ffffff });
                let knob_cx = if set { track[0] + track[2] - 9 } else { track[0] + 9 };
                c.circle_argb(knob_cx, track[1] + 9, 6, 0xffffffff);
            }
            What::ResetControls => {
                let (fill, border, fg) = if hot { (0xffffffff, 0xffffffff, INK_DARK) } else { (0x1effffff, BORDER_CRISP_ARGB, INK) };
                c.round_argb(w.at, 3, fill);
                c.stroke_round_argb(w.at, 3, 1.0, border);
                c.text(w.label, w.at, 12, 700, fg, LINE | DT_CENTER);
            }
            _ => {}
        }
    }

    // What to do now, or what the last change did.
    let band = [30, 428, 1092, 32];
    if let Some(k) = &s.capture {
        c.round_argb(band, 3, 0x3000_0000 | ROSE);
        c.stroke_round_argb(band, 3, 1.0, 0x9000_0000 | ROSE_BRIGHT);
        let mut text = capture_prompt(k);
        if !s.controls_note.is_empty() {
            text = format!("{text}  \u{00b7}  {}", s.controls_note);
        }
        c.text(&text, [band[0] + 14, band[1], band[2] - 28, band[3]], 12, 700, INK, LINE);
    } else if s.controls_note.is_empty() {
        c.text(
            "Click a row and press a key or mouse button  \u{00b7}  Right-click adds an extra key  \u{00b7}  Middle-click puts the default back  \u{00b7}  Saved at once",
            [44, 428, 1064, 32],
            12,
            400,
            DIM,
            LINE,
        );
    } else {
        c.text(&s.controls_note, [44, 428, 1064, 32], 12, 600, TEAL, LINE);
    }
    c.text(
        "Kept in %LOCALAPPDATA%\\revictory\\controls.txt (lines of your own stay)  \u{00b7}  The game reads it when it starts",
        [30, 516, 1092, 24],
        11,
        400,
        FAINT,
        LINE,
    );
}

/// A PlayStation face button's symbol around `(x, y)`, `r` from its middle.
fn draw_symbol(c: &Canvas, symbol: Symbol, x: i32, y: i32, r: i32, width: f32, argb: u32) {
    let (xf, yf, rf) = (x as f32, y as f32, r as f32);
    let line = |a: (f32, f32), b: (f32, f32)| c.line_argb(a.0.round() as i32, a.1.round() as i32, b.0.round() as i32, b.1.round() as i32, width, argb);
    match symbol {
        Symbol::Triangle => {
            let top = (xf, yf - rf);
            let left = (xf - rf * 0.95, yf + rf * 0.7);
            let right = (xf + rf * 0.95, yf + rf * 0.7);
            line(top, left);
            line(left, right);
            line(right, top);
        }
        Symbol::Circle => c.ring_argb(x, y, r, width, argb),
        Symbol::Cross => {
            let d = rf * 0.85;
            line((xf - d, yf - d), (xf + d, yf + d));
            line((xf - d, yf + d), (xf + d, yf - d));
        }
        Symbol::Square => {
            let d = rf * 0.8;
            line((xf - d, yf - d), (xf + d, yf - d));
            line((xf + d, yf - d), (xf + d, yf + d));
            line((xf + d, yf + d), (xf - d, yf + d));
            line((xf - d, yf + d), (xf - d, yf - d));
        }
    }
}

/// Where a leader line leaves row `r` of the PS5 PAD tab.
fn ps_row_edge(r: usize) -> (i32, i32) {
    let [x, y, w, h] = ps_row(r).at;
    (if r < 9 { x + w } else { x }, y + h / 2)
}

/// An original outline in the PlayStation pad's layout (no artwork of
/// anyone's): a light shell with a dark middle, the touchpad with the light
/// bar beside it (`light`, its colour), Create and Options, the D-pad's
/// four keys, the four symbol buttons, both sticks low in the middle with the
/// PS and mute buttons between them, L1/L2 and R1/R2; leader lines from the
/// rows, the row in use (`lit`) in rose.
fn draw_dualsense(c: &Canvas, lit: Option<usize>, light: u32) {
    let (cx, cy) = PAD_CENTER;
    let at = |(dx, dy): (i32, i32)| (cx + dx, cy + dy);
    let part = lit.and_then(|r| PS_ROWS.get(r)).map(|row| row.part);
    let glow = |p: Part| part == Some(p);
    const LIT: u32 = 0xff00_0000 | ROSE_BRIGHT;
    const KEY: u32 = 0xff2b2834;
    const KEY_EDGE: u32 = 0x60000000;
    // L2/R2, then L1/R1, behind the shell.
    for (side, trigger_part, bumper_part) in [(-1, Part::LeftTrigger, Part::LeftBumper), (1, Part::RightTrigger, Part::RightBumper)] {
        let trigger = [if side < 0 { cx - 166 } else { cx + 100 }, cy - 152, 66, 34];
        c.round_argb(trigger, 12, if glow(trigger_part) { 0xff4a2448 } else { 0xff2d2a36 });
        let (width, edge) = if glow(trigger_part) { (2.0, LIT) } else { (1.0, 0x66ffffff) };
        c.stroke_round_argb(trigger, 12, width, edge);
        let bumper = [if side < 0 { cx - 172 } else { cx + 80 }, cy - 118, 92, 20];
        c.round_argb(bumper, 8, if glow(bumper_part) { 0xff55294f } else { 0xff3a3644 });
        let (width, edge) = if glow(bumper_part) { (2.0, LIT) } else { (1.0, 0x80ffffff) };
        c.stroke_round_argb(bumper, 8, width, edge);
    }
    // The shell: wide on top, its grips flaring down and out.
    const SHELL: [(i32, i32); 28] = [
        (0, -96), (60, -98), (112, -104), (150, -98), (172, -76), (184, -38), (192, 16), (196, 76), (190, 114), (172, 134),
        (148, 130), (128, 104), (104, 74), (70, 58), (0, 62), (-70, 58), (-104, 74), (-128, 104), (-148, 130), (-172, 134),
        (-190, 114), (-196, 76), (-192, 16), (-184, -38), (-172, -76), (-150, -98), (-112, -104), (-60, -98),
    ];
    let shell = SHELL.map(|(dx, dy)| ((cx + dx) as f32, (cy + dy) as f32));
    c.curve_argb(&shell, 0xfff1eef6, 0xffc9c3d6, 0xd0ffffff);
    // The dark middle the sticks sit in.
    const MIDDLE: [(i32, i32); 14] = [
        (-96, -40), (-50, -32), (0, -30), (50, -32), (96, -40), (112, -8), (104, 30), (84, 54), (48, 62), (0, 64),
        (-48, 62), (-84, 54), (-104, 30), (-112, -8),
    ];
    let middle = MIDDLE.map(|(dx, dy)| ((cx + dx) as f32, (cy + dy) as f32));
    c.curve_argb(&middle, 0xff24212d, 0xff121018, 0x50ffffff);
    // The touchpad, and the light bar along its sides.
    let pad = [cx - 82, cy - 102, 164, 64];
    c.round_argb(pad, 10, 0xffe2deea);
    c.stroke_round_argb(pad, 10, 1.0, 0x50000000);
    for side in [-1, 1] {
        let (x0, x1) = (cx + side * 86, cx + side * 92);
        c.line_argb(x0, cy - 96, x1, cy - 42, 7.0, (light & 0x00ff_ffff) | 0x4000_0000);
        c.line_argb(x0, cy - 96, x1, cy - 42, 2.6, light);
    }

    // Leader lines, under the buttons they end at; the lit one last, on
    // top, with a dot where it ends. Their colour shows on the dark ground
    // and on the light shell.
    let mut order: Vec<usize> = (0..PS_ROWS.len()).filter(|&r| Some(r) != lit).collect();
    order.extend(lit.filter(|&r| r < PS_ROWS.len()));
    for r in order {
        let mut from = ps_row_edge(r);
        let (width, argb) = if lit == Some(r) { (1.6, LIT) } else { (1.0, 0xc0968ab0) };
        for (i, &point) in PS_ROWS[r].route.iter().enumerate() {
            let to = if i == 0 { (cx + point.0, from.1) } else { at(point) };
            c.line_argb(from.0, from.1, to.0, to.1, width, argb);
            from = to;
        }
        c.circle_argb(from.0, from.1, 2, if lit == Some(r) { LIT } else { 0xff968ab0 });
    }

    // Create and Options beside the touchpad.
    for (dx, p) in [(-100, Part::View), (100, Part::Menu)] {
        let key = [cx + dx - 4, cy - 96, 8, 16];
        c.round_argb(key, 4, if glow(p) { LIT } else { KEY });
        c.stroke_round_argb(key, 4, 1.0, if glow(p) { LIT } else { KEY_EDGE });
    }
    // The D-pad: four keys of their own.
    let (x, y) = at((-130, -40));
    for ((dx, dy), p) in [((0, -1), Part::PadUp), ((0, 1), Part::PadDown), ((-1, 0), Part::PadLeft), ((1, 0), Part::PadRight)] {
        let key = if dx == 0 { [x - 7, if dy < 0 { y - 26 } else { y + 8 }, 14, 18] } else { [if dx < 0 { x - 26 } else { x + 8 }, y - 7, 18, 14] };
        c.round_argb(key, 3, if glow(p) { LIT } else { KEY });
        c.stroke_round_argb(key, 3, 1.0, KEY_EDGE);
        let (dxf, dyf) = (dx as f32, dy as f32);
        let (tx, ty) = (x as f32 + dxf * 17.0, y as f32 + dyf * 17.0);
        let (px_, py_) = (dyf, -dxf);
        let tip = (tx + dxf * 4.0, ty + dyf * 4.0);
        c.triangle_argb([tip, (tx + px_ * 4.0, ty + py_ * 4.0), (tx - px_ * 4.0, ty - py_ * 4.0)], if glow(p) { 0xffffffff } else { 0xb0ffffff });
    }
    // The symbol buttons, each symbol in a colour of ours.
    for (symbol, (dx, dy), rgb, p) in [
        (Symbol::Triangle, (130, -62), TEAL, Part::FaceY),
        (Symbol::Circle, (152, -40), ROSE_BRIGHT, Part::FaceB),
        (Symbol::Cross, (130, -18), 0x7fa8ff, Part::FaceA),
        (Symbol::Square, (108, -40), 0xe58ae0, Part::FaceX),
    ] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 11, if glow(p) { 0xff4a2448 } else { KEY });
        c.ring_argb(x, y, 11, 1.0, KEY_EDGE);
        if glow(p) {
            c.ring_argb(x, y, 15, 2.0, LIT);
        }
        draw_symbol(c, symbol, x, y, 5, 1.6, 0xff00_0000 | if glow(p) { INK } else { rgb });
    }
    // The sticks, low in the middle.
    for ((dx, dy), p) in [((-52, 22), Part::LeftStick), ((52, 22), Part::RightStick)] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 22, 0xff0c0a10);
        let (width, edge) = if glow(p) { (2.0, LIT) } else { (1.0, 0x70ffffff) };
        c.ring_argb(x, y, 22, width, edge);
        c.circle_argb(x, y, 14, if glow(p) { 0xff57304f } else { 0xff2b2834 });
        c.ring_argb(x, y, 14, 1.0, 0x50ffffff);
        c.ring_argb(x, y, 9, 1.0, 0x24ffffff);
    }
    // The PS button (our monogram, not its logo) and the mute button.
    let (x, y) = at((0, 26));
    c.circle_argb(x, y, 10, 0xff1a1722);
    c.ring_argb(x, y, 10, 1.0, 0x60ffffff);
    c.draw_vi_monogram(x as f32 - 5.0, y as f32 - 4.0, 8.0, 0xcc00_0000 | ROSE);
    c.round_argb([x - 7, y + 18, 14, 5], 2, 0xff3a3644);
}

/// Small key caps from `right` leftward, as many as fit after `left`.
fn draw_key_caps(c: &Canvas, names: &[String], left: i32, right: i32, y: i32, h: i32) {
    let mut cx = right;
    for name in names.iter().rev() {
        let cw = (c.text_width(name, 11, 700) + 14).max(24);
        if cx - cw < left {
            break;
        }
        cx -= cw;
        let cap = [cx, y + 5, cw, h - 10];
        let mouse = name.ends_with("MB") || name.starts_with("MB");
        c.round_argb(cap, 4, if mouse { 0x2a00_0000 | ROSE } else { 0x22ffffff });
        c.stroke_round_argb(cap, 4, 1.0, if mouse { 0x9000_0000 | ROSE } else { 0x58ffffff });
        c.text(name, cap, 11, 700, SUBTEXT, LINE | DT_CENTER);
        cx -= 5;
    }
}

fn draw_playstation_stage(c: &Canvas, s: &State) {
    c.gradient_diag_argb([0, TOP_H, WIDTH, BOTTOM_Y - TOP_H], SHELL_TOP_ARGB, SHELL_BOT_ARGB);
    c.text("PLAYSTATION PAD", [30, 64, 400, 22], 13, 700, INK, LINE);
    c.text(
        "DualSense, DualSense Edge or DualShock 4, USB or Bluetooth: no Steam Input needed  \u{00b7}  keys: the keyboard's for the same",
        [380, 64, 742, 22],
        11,
        400,
        DIM,
        LINE | DT_RIGHT,
    );

    let hot_row = s.hot.and_then(|n| match WIDGETS[n].what {
        What::PsRow(r) => Some(usize::from(r)),
        _ => None,
    });
    // The light bar: the PS5 build's default blue when its effects are on.
    let light = match s.choices.pad {
        1 | 2 => 0xff3d8bff,
        _ => 0xff5a5f7a,
    };
    draw_dualsense(c, hot_row, light);

    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(Tab::PlayStation) {
            continue;
        }
        let hot = s.hot == Some(n);
        let [x, y, wide, h] = w.at;
        match w.what {
            What::PsRow(r) => {
                let row = &PS_ROWS[usize::from(r)];
                let control = &CONTROL_ROWS[row.control];
                c.round_argb(w.at, 3, if hot { 0x2affffff } else { 0x14ffffff });
                c.stroke_round_argb(w.at, 3, 1.0, if hot { 0x66ffffff } else { HAIRLINE_SOFT_ARGB });
                let chip = [x + 6, y + 6, 58, h - 12];
                c.round_argb(chip, 3, 0x2800_0000 | ROSE);
                match row.symbol {
                    Some(symbol) => draw_symbol(c, symbol, chip[0] + chip[2] / 2, chip[1] + chip[3] / 2, 6, 1.6, 0xff00_0000 | ROSE_TOGGLE),
                    None => c.text(row.tag, chip, 10, 700, ROSE_TOGGLE, LINE | DT_CENTER),
                }
                c.text(control.action, [x + 72, y, 130, h], 13, 600, INK, LINE);
                let label_end = x + 72 + c.text_width(control.action, 13, 600) + 10;
                let names = row_keys(control, &s.controls);
                if names.is_empty() {
                    c.text("NO KEY", [label_end, y, x + wide - 6 - label_end, h], 11, 700, FAINT, LINE | DT_RIGHT);
                } else {
                    draw_key_caps(c, &names, label_end, x + wide - 6, y, h);
                }
            }
            What::Pad => {
                c.round_argb(w.at, 3, if hot { 0x2affffff } else { 0x14ffffff });
                c.stroke_round_argb(w.at, 3, 1.0, if hot { 0x66ffffff } else { HAIRLINE_SOFT_ARGB });
                c.text(w.label, [x + 12, y, 180, h], 13, 600, INK, LINE);
                let (all, at) = values(What::Pad, &s.choices);
                let value = all.get(at).map_or("", String::as_str);
                c.text(value, [x + wide - 220, y, 166, h], 13, 700, if s.choices.pad == 0 { DIM } else { INK }, LINE | DT_RIGHT);
                c.text("\u{2039}", [x + wide - 48, y - 2, 20, h], 19, 600, INK, LINE | DT_CENTER);
                c.text("\u{203a}", [x + wide - 26, y - 2, 20, h], 19, 600, INK, LINE | DT_CENTER);
            }
            _ => {}
        }
    }

    // What the chosen effects do.
    let effects: [(&str, bool); 4] = match s.choices.pad {
        1 => [("ADAPTIVE TRIGGERS", true), ("LIGHT BAR", true), ("HAPTICS (USB)", true), ("PS5 RUMBLE", true)],
        2 => [("ADAPTIVE TRIGGERS", false), ("LIGHT BAR", true), ("HAPTICS (USB)", false), ("PS5 RUMBLE", false)],
        _ => [("ADAPTIVE TRIGGERS", false), ("LIGHT BAR", false), ("HAPTICS (USB)", false), ("PS5 RUMBLE", false)],
    };
    let mut ex = 516;
    for (name, on) in effects {
        let cw = c.text_width(name, 10, 700) + 20;
        let chip = [ex, 478, cw, 24];
        c.round_argb(chip, 3, if on { 0x2400_0000 | TEAL } else { 0x10ffffff });
        c.stroke_round_argb(chip, 3, 1.0, if on { 0x9000_0000 | TEAL } else { HAIRLINE_SOFT_ARGB });
        c.text(name, chip, 10, 700, if on { TEAL } else { FAINT }, LINE | DT_CENTER);
        ex += cw + 8;
    }

    c.text(
        "Hover a row to find its button  \u{00b7}  Click a row to change its keyboard keys  \u{00b7}  The touchpad's click also opens the map  \u{00b7}  PS and mute buttons do nothing",
        [44, 428, 1064, 32],
        12,
        400,
        DIM,
        LINE,
    );
    c.text(
        "Read over HID beside any Xbox pad  \u{00b7}  The effects need VICTORY_DUALSENSE (or DUALSHOCK), which this sets  \u{00b7}  Haptics need USB",
        [30, 516, 1092, 24],
        11,
        400,
        FAINT,
        LINE,
    );
}

fn draw_bottom_bar(c: &Canvas, s: &State) {
    c.fill_rect_argb([0, BOTTOM_Y, WIDTH, BOTTOM_H], BOTTOM_BAR_ARGB);
    c.line_argb(0, BOTTOM_Y, WIDTH, BOTTOM_Y, 1.0, HAIRLINE_ARGB);
    // Subtle GTA VI rose-pink shimmer accent fading across the left half of the dock edge.
    c.gradient_h_argb([0, BOTTOM_Y + 1, 460, 2], 0, 0x9000_0000 | ROSE_TOGGLE, ROSE_TOGGLE);

    // Left: live system & launcher status strip (status headline + compact status chips + telemetry line).
    let exe_ok = Path::new(&s.choices.exe).is_file();
    let busy = BUSY.load(Ordering::Acquire);
    let is_error = s.status.starts_with("Ended with") || s.status.starts_with("Not started");
    let (dot_col, state_label, state_col) = if busy {
        (ROSE_BRIGHT, "WORKING", ROSE_BRIGHT)
    } else if !exe_ok {
        (AMBER, "GAME MISSING", AMBER)
    } else if is_error {
        (AMBER, "LAST RUN ERROR", AMBER)
    } else {
        (TEAL, "READY TO PLAY", INK)
    };

    if let Some((n, area)) = WIDGETS.iter().enumerate().find(|(_, w)| w.what == What::StatusArea) {
        if let Some(p) = &s.progress {
            // Live embedded progress bar for shader translation & pipeline warming.
            let x = area.at[0] + 6;
            let w = area.at[2] - 16;
            let row1_y = area.at[1] + 2;
            c.circle_argb(x + 4, row1_y + 10, 4, 0xff00_0000 | ROSE_BRIGHT);
            let heading = if p.steps > 1 {
                format!("STEP {}/{}  \u{00b7}  {}", p.step, p.steps, p.title.to_ascii_uppercase())
            } else {
                p.title.to_ascii_uppercase()
            };
            c.text(&heading, [x + 16, row1_y, w - 116, 20], 12, 700, INK, LINE);
            let pct_text = if p.total > 0 {
                format!("{}%", (p.done.min(p.total) * 100) / p.total)
            } else {
                "WORKING".to_owned()
            };
            let pct_col = if p.total > 0 && p.done >= p.total { TEAL } else { ROSE_BRIGHT };
            c.text(&pct_text, [x + w - 96, row1_y, 96, 20], 12, 700, pct_col, LINE | DT_RIGHT);

            let bar = [x, area.at[1] + 27, w, 10];
            c.round_argb(bar, 5, 0x24ffffff);
            c.stroke_round_argb(bar, 5, 1.0, 0x40ffffff);
            let fill_w = if p.total > 0 {
                let ratio = p.done.min(p.total) as f64 / p.total as f64;
                ((w as f64) * ratio).round() as i32
            } else {
                (w / 4).max(40)
            };
            if fill_w > 0 {
                let fill = [bar[0], bar[1], fill_w.clamp(10, w), bar[3]];
                if p.total > 0 && p.done >= p.total {
                    c.round_argb(fill, 5, 0xff00_0000 | TEAL);
                } else {
                    c.gradient_h_argb(fill, 5, 0xff00_0000 | ROSE_BRIGHT, 0xff00_0000 | ORANGE);
                }
            }
            c.text(&p.detail, [x, area.at[1] + 42, w, 20], 12, 400, SUBTEXT, LINE);
        } else {
            let hot = s.hot == Some(n);
            if hot {
                c.round_argb(area.at, 4, 0x14ffffff);
            }
            let row1_y = area.at[1] + 5;
            c.circle_argb(area.at[0] + 10, row1_y + 11, 4, 0xff00_0000 | dot_col);
            c.text(state_label, [area.at[0] + 22, row1_y, 122, 22], 12, 700, state_col, LINE);

            // Compact status badges along row 1.
            let mut cx = area.at[0] + 148;
            let cache_badge = match s.cache {
                CacheHealth::Checking => ("CHECKING...", SUBTEXT, 86),
                CacheHealth::Cold => ("CACHE COLD", AMBER, 86),
                CacheHealth::NeedsWork(_) => ("REBUILD CACHE", AMBER, 104),
                CacheHealth::Warm(_) => ("CACHE WARM", TEAL, 88),
            };
            let badges: [(&str, u32, i32); 3] = [
                cache_badge,
                if s.choices.safe() { ("SAFE MODE", AMBER, 80) } else { ("FAST MODE", TEAL, 80) },
                if s.choices.prepare {
                    ("AUTO-WARM", ROSE, 84)
                } else if s.choices.log {
                    ("LOGS ON", SUBTEXT, 68)
                } else {
                    ("LOGS OFF", FAINT, 72)
                },
            ];
            for (label, col, bw) in badges {
                let chip = [cx, row1_y + 1, bw, 20];
                c.round_argb(chip, 3, 0x2200_0000 | col);
                c.stroke_round_argb(chip, 3, 1.0, 0x5500_0000 | col);
                c.text(label, chip, 10, 700, col, LINE | DT_CENTER);
                cx += bw + 8;
            }

            // Row 2: hover help, active job / post-run message, cache alert, or live telemetry.
            let has_live_msg = !s.status.is_empty()
                && s.status != "Ready."
                && !s.status.starts_with("Choose the game");
            let hovered_help = s
                .hot
                .map(|idx| &WIDGETS[idx])
                .filter(|w| w.what != What::StatusArea && (w.scope == Scope::Global || matches!(s.tab, Tab::Home | Tab::Controls | Tab::PlayStation)))
                .map(|w| w.help);

            let (detail, detail_col): (String, u32) = if let Some(help) = hovered_help {
                (help.to_owned(), DIM)
            } else if busy {
                (s.status.clone(), ROSE)
            } else if is_error {
                (s.status.clone(), AMBER)
            } else if has_live_msg {
                (s.status.clone(), TEAL)
            } else if !exe_ok {
                (format!("Click here to locate {TITLE} and enable launch."), AMBER)
            } else if matches!(s.cache, CacheHealth::Cold | CacheHealth::NeedsWork(_)) {
                let (msg, col) = cache_summary(s.cache);
                (format!("{msg}  \u{00b7}  Click here to open Game & Tools"), col)
            } else {
                let overrides = extra(&s.choices.extra).len();
                let mut parts = vec!["FidelityFX 2.4.0 bundled".to_owned(), "In-game F1 sync active".to_owned()];
                if overrides > 0 {
                    parts.push(format!("{overrides} override{}", if overrides == 1 { "" } else { "s" }));
                } else {
                    parts.push("Game binary verified".to_owned());
                }
                (parts.join("  \u{00b7}  "), SUBTEXT)
            };
            c.text(&detail, [area.at[0] + 6, area.at[1] + 34, area.at[2] - 12, 22], 12, 400, detail_col, LINE);
        }
    }

    // Far-right hero PLAY button (or CANCEL while a build/warm job runs).
    if let Some((n, w)) = WIDGETS.iter().enumerate().find(|(_, w)| w.what == What::Play) {
        let has_progress = s.progress.is_some();
        let on = usable(w.what, &s.choices, has_progress);
        let hot = on && s.hot == Some(n);
        if has_progress {
            let (fill, border, fg) = if hot {
                (0xff00_0000 | CLOSE_HOT, 0xffffffff, INK)
            } else {
                (0x3000_0000 | CLOSE_HOT, 0xcc00_0000 | ROSE_BRIGHT, ROSE_BRIGHT)
            };
            c.round_argb(w.at, 4, fill);
            c.stroke_round_argb(w.at, 4, 1.0, border);
            c.text("CANCEL", w.at, 17, 700, fg, LINE | DT_CENTER);
        } else if on {
            let (l, r) = if hot { (ROSE_HOT, ORANGE_HOT) } else { (ROSE_BRIGHT, ORANGE) };
            c.gradient_h_argb(w.at, 4, 0xff00_0000 | l, 0xff00_0000 | r);
            c.stroke_round_argb(w.at, 4, 1.0, if hot { 0x90ffffff } else { 0x44ffffff });
            // Crisp vector play triangle.
            let tx = w.at[0] as f32 + 72.0;
            let ty = w.at[1] as f32 + (w.at[3] as f32) * 0.5;
            c.triangle_argb([(tx, ty - 7.5), (tx, ty + 7.5), (tx + 12.5, ty)], 0xff00_0000 | INK_DARK);
            c.text("PLAY", [w.at[0] + 20, w.at[1], w.at[2] - 20, w.at[3]], 19, 700, INK_DARK, LINE | DT_CENTER);
        } else {
            c.round_argb(w.at, 4, 0xff2b1f3f);
            c.stroke_round_argb(w.at, 4, 1.0, HAIRLINE_ARGB);
            c.text("BUSY...", w.at, 17, 700, FAINT, LINE | DT_CENTER);
        }
    }
}

fn draw(c: &Canvas, s: &State) {
    let a = assets();
    // Full-bleed Vice City sunset waterfront illustration.
    if a.background != 0 {
        c.image(a.background, [0, 0, WIDTH, HEIGHT]);
    } else {
        c.fill_rect_argb([0, 0, WIDTH, HEIGHT], 0xff00_0000 | NIGHT_RGB);
    }

    match s.tab {
        Tab::Home => draw_home(c, s, a),
        Tab::Graphics | Tab::Performance | Tab::Tools => draw_settings_stage(c, s),
        Tab::Controls => draw_controls_stage(c, s),
        Tab::PlayStation => draw_playstation_stage(c, s),
    }

    draw_top_bar(c, s);
    draw_bottom_bar(c, s);

    // Subtle crisp outer border around the frameless window.
    c.stroke_round_argb([0, 0, WIDTH - 1, HEIGHT - 1], 0, 1.0, 0x38ffffff);
}

fn paint(window: HWND) {
    let mut p = PAINTSTRUCT::default();
    // SAFETY: one off-screen painting of our window, blitted once to prevent flicker.
    unsafe {
        let dc = BeginPaint(window, &mut p);
        let (w, h) = (px(WIDTH), px(HEIGHT));
        let memory = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, w, h);
        let old = SelectObject(memory, bitmap);
        let night = CreateSolidBrush(colour(NIGHT_RGB));
        FillRect(memory, &RECT { left: 0, top: 0, right: w, bottom: h }, night);
        DeleteObject(night);
        SetBkMode(memory, TRANSPARENT as i32);
        let mut graphics = null_mut();
        if GdipCreateFromHDC(memory, &mut graphics) == Ok {
            GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
            GdipSetInterpolationMode(graphics, InterpolationModeHighQualityBicubic);
            let canvas = Canvas { graphics, dc: memory };
            with(|s| draw(&canvas, s));
            GdipDeleteGraphics(graphics);
        }
        BitBlt(dc, 0, 0, w, h, memory, 0, 0, SRCCOPY);
        SelectObject(memory, old);
        DeleteObject(bitmap);
        DeleteDC(memory);
        EndPaint(window, &p);
    }
}

fn again(window: HWND) {
    // SAFETY: our window.
    unsafe { InvalidateRect(window, null(), 0) };
}

fn sync_edits(window: HWND, tab: Tab) {
    // SAFETY: child EDIT controls of our window; only shown on the tab that hosts them.
    unsafe {
        let exe = GetDlgItem(window, EXE);
        let extra = GetDlgItem(window, EXTRA);
        if !exe.is_null() {
            ShowWindow(exe, if tab == Tab::Tools { SW_SHOW } else { SW_HIDE });
        }
        if !extra.is_null() {
            ShowWindow(extra, if tab == Tab::Performance { SW_SHOW } else { SW_HIDE });
        }
    }
}

fn switch_tab(window: HWND, tab: Tab) {
    let leaving_perf = with(|s| s.tab == Tab::Performance && tab != Tab::Performance).unwrap_or(false);
    let changed = with(|s| {
        if s.tab == tab {
            return false;
        }
        s.tab = tab;
        s.hot = None;
        s.selected = first_inspectable(tab);
        true
    })
    .unwrap_or(false);
    if changed {
        if leaving_perf {
            let typed = text(window, EXTRA).trim().to_owned();
            let extra_changed = with(|s| {
                if s.choices.extra != typed {
                    s.choices.extra = typed;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if extra_changed {
                refresh_cache(window);
            }
        }
        sync_edits(window, tab);
        // SAFETY: return focus to main window so Q/E/Enter/Esc keep working cleanly.
        unsafe { SetFocus(window) };
        again(window);
    }
}

fn text(window: HWND, id: i32) -> String {
    let mut buffer = vec![0u16; 4096];
    // SAFETY: a control of our window, and the buffer's length.
    let n = unsafe { GetWindowTextW(GetDlgItem(window, id), buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..n.max(0) as usize])
}

fn set_text(window: HWND, id: i32, text: &str) {
    // SAFETY: a control of our window, a NUL-terminated text.
    unsafe { SetWindowTextW(GetDlgItem(window, id), wide(text).as_ptr()) };
}

pub(super) fn status(window: HWND, text: &str) {
    with(|s| s.status = text.to_owned());
    again(window);
}

pub(super) fn progress(window: HWND, p: Option<Progress>) {
    with(|s| s.progress = p);
    again(window);
}

pub(super) fn cache_updated(window: HWND, health: CacheHealth) {
    with(|s| s.cache = health);
    again(window);
}

fn refresh_cache(window: HWND) {
    with(|s| s.cache = CacheHealth::Checking);
    again(window);
    probe_cache(window, chosen(window));
}

pub(super) fn say(window: HWND, text: &str) {
    // SAFETY: NUL-terminated texts.
    unsafe { MessageBoxW(window, wide(text).as_ptr(), wide("ReVIctory").as_ptr(), MB_OK | MB_ICONWARNING) };
}

pub(super) fn hide(window: HWND) {
    // SAFETY: our window.
    unsafe { ShowWindow(window, SW_HIDE) };
}

pub(super) fn done(window: HWND, code: u32, job: Job) {
    // SAFETY: a message to our window (gone: not delivered).
    unsafe { PostMessageW(window, DONE, code as WPARAM, job as LPARAM) };
}

/// What the window shows, with what is typed in.
fn chosen(window: HWND) -> Choices {
    let (exe, extra) = (text(window, EXE), text(window, EXTRA));
    with(|s| {
        s.choices.exe = exe.trim().trim_matches('"').to_owned();
        s.choices.extra = extra.trim().to_owned();
        s.choices.clone()
    })
    .unwrap_or_default()
}

fn show(window: HWND, c: Choices) {
    set_text(window, EXE, &c.exe);
    set_text(window, EXTRA, &c.extra);
    with(|s| s.choices = c);
    again(window);
}

fn browse(window: HWND) {
    let mut file = vec![0u16; 1024];
    let filter = wide(&format!("The game ({TITLE})\0{TITLE}\0Programs\0*.exe\0"));
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: window,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: a filled description whose buffers outlive the call.
    if unsafe { GetOpenFileNameW(&mut dialog) } != 0 {
        let n = file.iter().position(|&c| c == 0).unwrap_or(0);
        let picked = String::from_utf16_lossy(&file[..n]);
        set_text(window, EXE, &picked);
        with(|s| {
            s.choices.exe = picked;
            if s.status.starts_with("Choose the game") {
                s.status = "Ready.".to_owned();
            }
        });
        again(window);
    }
}

/// The visible widget at `(x, y)` (96-DPI logical coordinates) for `tab`.
fn under(tab: Tab, x: i32, y: i32) -> Option<usize> {
    WIDGETS.iter().position(|w| {
        (w.scope == Scope::Global || w.scope == Scope::Tab(tab))
            && (w.at[0]..w.at[0] + w.at[2]).contains(&x)
            && (w.at[1]..w.at[1] + w.at[3]).contains(&y)
    })
}

fn pressed(window: HWND, n: usize, x: i32, back: bool) {
    let w = &WIDGETS[n];
    if !with(|s| usable(w.what, &s.choices, s.progress.is_some())).unwrap_or(false) {
        return;
    }
    if w.scope == Scope::Tab(Tab::Controls) {
        return controls_pressed(window, n, x, back);
    }
    if let What::PsRow(r) = w.what {
        // The keys of its action are changed where all keys are.
        let row = PS_ROWS[usize::from(r)].control;
        switch_tab(window, Tab::Controls);
        with(|s| {
            s.selected = WIDGETS.iter().position(|w| w.what == What::Bind(row as u8));
            s.capture = Some(Capture { row, step: 0, extra: back, since: Instant::now() });
            s.controls_note.clear();
        });
        again(window);
        return;
    }
    match w.kind {
        Kind::Tab => {
            if let Some(tab) = tab_of(w.what) {
                switch_tab(window, tab);
            }
            return;
        }
        Kind::WinBtn => {
            // SAFETY: our own window.
            unsafe {
                match w.what {
                    What::Minimize => {
                        ShowWindow(window, SW_MINIMIZE);
                    }
                    What::Close => {
                        PostMessageW(window, WM_CLOSE, 0, 0);
                    }
                    _ => {}
                }
            }
            return;
        }
        Kind::HomePill => {
            let missing = with(|s| !Path::new(&s.choices.exe).is_file()).unwrap_or(false);
            if missing {
                browse(window);
            } else {
                switch_tab(window, Tab::Graphics);
            }
            return;
        }
        Kind::BottomLink => {
            if with(|s| s.progress.is_some()).unwrap_or(false) {
                return;
            }
            let missing = with(|s| !Path::new(&s.choices.exe).is_file()).unwrap_or(false);
            if missing {
                browse(window);
            } else {
                switch_tab(window, Tab::Tools);
            }
            return;
        }
        Kind::Step => {
            // Clicking the left arrow (`‹`) steps back; clicking the right arrow (`›`) or value steps forward.
            let left_arrow = x >= w.at[0] + w.at[2] - 50 && x < w.at[0] + w.at[2] - 26;
            let back = back || left_arrow;
            with(|s| {
                s.selected = Some(n);
                let (all, at) = values(w.what, &s.choices);
                let len = all.len().max(1);
                choose(w.what, if back { (at + len - 1) % len } else { (at + 1) % len }, &mut s.choices);
            });
        }
        Kind::Switch => {
            with(|s| {
                s.selected = Some(n);
                if let Some(b) = switch_of(w.what, &mut s.choices) {
                    *b = !*b;
                }
            });
            if matches!(w.what, What::Fast | What::GpuOpt) {
                refresh_cache(window);
            }
        }
        Kind::Button => act(window, w.what),
        // (The Controls tab's, handled above.)
        Kind::Bind => {}
    }
    again(window);
}

/// The next mouse look speed of [`SENS_STEPS`] up (or `back` down), round
/// the ends; from one in between, the nearest that way.
fn sens_step(now: f32, back: bool) -> f32 {
    if back {
        SENS_STEPS.iter().rev().find(|&&v| v < now - 0.001).copied().unwrap_or(SENS_STEPS[SENS_STEPS.len() - 1])
    } else {
        SENS_STEPS.iter().find(|&&v| v > now + 0.001).copied().unwrap_or(SENS_STEPS[0])
    }
}

/// A click on the Controls tab: a row waits for a key, the mouse settings
/// change and are saved.
fn controls_pressed(window: HWND, n: usize, x: i32, back: bool) {
    let w = &WIDGETS[n];
    let save = with(|s| {
        s.selected = Some(n);
        let c = &mut s.controls;
        let note = match w.what {
            What::Bind(r) => {
                s.capture = Some(Capture { row: usize::from(r), step: 0, extra: back, since: Instant::now() });
                s.controls_note.clear();
                return false;
            }
            What::MouseSens => {
                let left_arrow = x >= w.at[0] + w.at[2] - 50 && x < w.at[0] + w.at[2] - 26;
                c.mouse_sens = sens_step(c.mouse_sens, back || left_arrow);
                format!("Mouse sensitivity {:.2}.", c.mouse_sens)
            }
            What::InvertY => {
                c.invert_y = !c.invert_y;
                if c.invert_y { "Mouse Y inverted.".into() } else { "Mouse Y not inverted.".into() }
            }
            What::MouseLook => {
                c.mouse_look = !c.mouse_look;
                if c.mouse_look {
                    "Mouse look on: a click in the game's window takes the mouse.".into()
                } else {
                    "Mouse look off: the mouse only presses its buttons.".into()
                }
            }
            What::ResetControls => {
                *c = Controls::default();
                s.capture = None;
                "Every control is back to its default.".into()
            }
            _ => return false,
        };
        s.controls_note = note;
        true
    })
    .unwrap_or(false);
    if save {
        save_controls(window);
    }
    again(window);
}

/// Saves the Controls tab's settings at once (the game reads them when it
/// starts).
fn save_controls(window: HWND) {
    let Some(c) = with(|s| s.controls.clone()) else { return };
    if let Err(e) = keep_controls(&c) {
        with(|s| s.controls_note = format!("The controls could not be saved: {e:#}"));
    }
    again(window);
}

/// Whether a row of the Controls tab waits for a key.
fn capturing() -> bool {
    with(|s| s.capture.is_some()).unwrap_or(false)
}

/// A key or mouse button pressed while a row waits for one.
fn capture_key(window: HWND, vk: u8) {
    if with(|s| take_key(s, vk)).unwrap_or(false) {
        save_controls(window);
    }
    again(window);
}

/// `vk` for the row that waits for a key: bound (taken from another
/// binding that had it; a stick's row then waits for its next direction),
/// or Esc cancels and Delete keeps only the first key. Whether the
/// controls changed.
fn take_key(s: &mut State, vk: u8) -> bool {
    let Some(mut k) = s.capture else { return false };
    let row = &CONTROL_ROWS[k.row];
    match vk {
        0x1B => {
            s.capture = None;
            s.controls_note = "Cancelled.".into();
            false
        }
        0x2E => {
            for &b in row.bindings {
                s.controls.clear_extra(b);
            }
            s.capture = None;
            s.controls_note = format!("{}: only the first key is kept.", row.action);
            true
        }
        0x70 => {
            s.controls_note = "F1 opens the menu in the game: it cannot be bound.".into();
            false
        }
        _ if !ctl::bindable(vk) => {
            s.controls_note = "That key cannot be bound; press another.".into();
            false
        }
        _ => {
            let b = row.bindings[k.step];
            let from = if k.extra { s.controls.add_extra(b, vk) } else { s.controls.set_first(b, vk) };
            let mut note = format!("{}: {}", BINDINGS[b].action, shown(vk));
            if let Some(from) = from {
                let left = if s.controls.keys[from].is_empty() { ", which has no key now" } else { "" };
                note = format!("{note} (taken from {}{left})", BINDINGS[from].action);
            }
            s.controls_note = note;
            k.step += 1;
            s.capture = (k.step < row.bindings.len()).then_some(k);
            true
        }
    }
}

/// Puts row `r`'s defaults back (a binding that had one of those keys
/// loses it).
fn reset_row(s: &mut State, r: usize) {
    for &b in CONTROL_ROWS[r].bindings {
        s.controls.reset(b);
    }
    s.capture = None;
    s.controls_note = format!("{}: back to its default.", CONTROL_ROWS[r].action);
}

/// The key of a `WM_KEYDOWN`, with left and right Shift, Ctrl and Alt told
/// apart (scan code and extended-key flag).
fn typed_key(w: WPARAM, l: LPARAM) -> u8 {
    let extended = (l >> 24) & 1 == 1;
    match w as u8 {
        0x10 => {
            if (l >> 16) & 0xff == 0x36 { 0xA1 } else { 0xA0 }
        }
        0x11 => {
            if extended { 0xA3 } else { 0xA2 }
        }
        0x12 => {
            if extended { 0xA5 } else { 0xA4 }
        }
        vk => vk,
    }
}

fn act(window: HWND, what: What) {
    let jobs = match what {
        What::Browse => return browse(window),
        What::Defaults => {
            let exe = chosen(window).exe;
            show(window, Choices { exe, ..Choices::default() });
            refresh_cache(window);
            return;
        }
        What::Safe => {
            with(|s| {
                let c = &mut s.choices;
                (c.fast, c.stream, c.soft, c.gpu_opt, c.inplace) = (false, false, false, false, 0);
            });
            refresh_cache(window);
            return;
        }
        What::ToolsLogs => {
            if let Result::Ok(home) = home() {
                let _ = std::fs::create_dir_all(home.join("logs"));
                let _ = std::process::Command::new("explorer.exe").arg(home.join("logs")).spawn();
            }
            return;
        }
        What::Shaders => vec![Job::Shaders],
        What::Warm => vec![Job::Warm],
        What::WarmAll => vec![Job::WarmAll],
        What::Play if with(|s| s.progress.is_some()).unwrap_or(false) => {
            cancel();
            status(window, "Cancelling...");
            return;
        }
        What::Play if with(|s| s.choices.prepare).unwrap_or(false) => vec![Job::Shaders, Job::Warm, Job::Play],
        What::Play => vec![Job::Play],
        _ => return,
    };
    let c = chosen(window);
    if !Path::new(&c.exe).is_file() {
        return say(window, &format!("Choose the game's {TITLE} first (or put this program into its folder)."));
    }
    if let Err(e) = keep(&c) {
        say(window, &format!("The settings could not be saved: {e:#}"));
    }
    start(window, jobs, c);
}

unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let place = || {
        let dpi = DPI.load(Ordering::Relaxed) as i32;
        let [x, y] = [l & 0xffff, l >> 16 & 0xffff].map(|v| i32::from(v as u16 as i16) * 96 / dpi);
        (x, y)
    };
    match message {
        WM_PAINT => {
            paint(window);
            0
        }
        WM_ERASEBKGND => 1,
        // A row of the Controls tab waits for a key or mouse button: it
        // gets every one, nothing else does.
        WM_KEYDOWN | WM_SYSKEYDOWN if capturing() => {
            SWALLOW_KEY.store(true, Ordering::Relaxed);
            capture_key(window, typed_key(w, l));
            0
        }
        WM_CHAR | WM_SYSCHAR if SWALLOW_KEY.load(Ordering::Relaxed) => 0,
        WM_KEYUP | WM_SYSKEYUP if SWALLOW_KEY.swap(false, Ordering::Relaxed) => 0,
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONDBLCLK
        | WM_XBUTTONDOWN | WM_XBUTTONDBLCLK
            if capturing() =>
        {
            // A click on the top or bottom bar (another tab, Play, close)
            // is no binding: it cancels, and does what it does.
            let (_, y) = place();
            if !(TOP_H..BOTTOM_Y).contains(&y) {
                with(|s| {
                    s.capture = None;
                    s.controls_note = "Cancelled.".into();
                });
                again(window);
                // SAFETY: as the system called us; no row waits for a key now.
                return unsafe { procedure(window, message, w, l) };
            }
            let vk = match message {
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => 0x01,
                WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => 0x02,
                WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => 0x04,
                _ if (w >> 16) & 0xffff == 2 => 0x06,
                _ => 0x05,
            };
            // The second click of a double click on the row is no binding.
            let echo = matches!(message, WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK)
                && with(|s| s.capture.is_some_and(|k| k.step == 0 && k.since.elapsed() < Duration::from_millis(500)))
                    .unwrap_or(false);
            if !echo {
                capture_key(window, vk);
            }
            if matches!(message, WM_XBUTTONDOWN | WM_XBUTTONDBLCLK) { 1 } else { 0 }
        }
        WM_ACTIVATEAPP if w == 0 => {
            with(|s| {
                if s.capture.take().is_some() {
                    s.controls_note = "Cancelled.".into();
                }
            });
            again(window);
            // SAFETY: as the system called us.
            unsafe { DefWindowProcW(window, message, w, l) }
        }
        WM_MOUSEMOVE => {
            let (x, y) = place();
            let now = with(|s| under(s.tab, x, y)).flatten();
            let changed = with(|s| {
                let prev = std::mem::replace(&mut s.hot, now);
                if let Some(i) = now
                    && WIDGETS[i].scope == Scope::Tab(s.tab)
                    && matches!(WIDGETS[i].kind, Kind::Step | Kind::Switch | Kind::Button)
                {
                    s.selected = Some(i);
                }
                prev != now
            })
            .unwrap_or(false);
            if changed {
                again(window);
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: window,
                dwHoverTime: 0,
            };
            // SAFETY: a filled description of our window.
            unsafe { TrackMouseEvent(&mut track) };
            0
        }
        MOUSE_LEAVE => {
            with(|s| s.hot = None);
            again(window);
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
            let (x, y) = place();
            // SAFETY: our window.
            unsafe { SetFocus(window) };
            let hit = with(|s| under(s.tab, x, y)).flatten();
            if let Some(n) = hit {
                let back = message == WM_RBUTTONDOWN;
                if !back || matches!(WIDGETS[n].kind, Kind::Step | Kind::Bind) {
                    pressed(window, n, x, back);
                }
            } else if message == WM_LBUTTONDOWN && y < TOP_H {
                // Drag the frameless launcher by any empty region of the top bar.
                // SAFETY: standard Win32 title-bar drag initiation for our window.
                unsafe {
                    ReleaseCapture();
                    SendMessageW(window, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
                }
            }
            0
        }
        // A middle click on a row of the Controls tab puts its defaults back.
        WM_MBUTTONDOWN => {
            let (x, y) = place();
            let row = with(|s| under(s.tab, x, y)).flatten().and_then(|n| match WIDGETS[n].what {
                What::Bind(r) => Some(usize::from(r)),
                _ => None,
            });
            if let Some(r) = row {
                with(|s| reset_row(s, r));
                save_controls(window);
            }
            0
        }
        WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT => {
            if w as HWND != window {
                // SAFETY: let child EDIT controls keep their I-beam cursor.
                return unsafe { DefWindowProcW(window, message, w, l) };
            }
            let mut at = POINT::default();
            // SAFETY: pointer position in our window's client space.
            let hand = unsafe {
                GetCursorPos(&mut at);
                ScreenToClient(window, &mut at);
                let dpi = DPI.load(Ordering::Relaxed) as i32;
                let (cx, cy) = (at.x * 96 / dpi, at.y * 96 / dpi);
                with(|s| {
                    under(s.tab, cx, cy).is_some_and(|n| {
                        let w = &WIDGETS[n];
                        if w.what == What::StatusArea && s.progress.is_some() {
                            return false;
                        }
                        usable(w.what, &s.choices, s.progress.is_some())
                    })
                })
                .unwrap_or(false)
            };
            // SAFETY: a standard system cursor.
            unsafe { SetCursor(LoadCursorW(null_mut(), if hand { IDC_HAND } else { IDC_ARROW })) };
            1
        }
        WM_CTLCOLOREDIT => {
            static BRUSH: OnceLock<usize> = OnceLock::new();
            // SAFETY: the edit's own device context; a brush for the process's life.
            unsafe {
                SetTextColor(w as HDC, colour(INK));
                SetBkColor(w as HDC, colour(FIELD_RGB));
                *BRUSH.get_or_init(|| CreateSolidBrush(colour(FIELD_RGB)) as usize) as LRESULT
            }
        }
        WM_COMMAND if (w >> 16) as u32 == EN_CHANGE => {
            // Keep bottom bar status live as the user edits the game path.
            let id = (w & 0xffff) as i32;
            if id == EXE {
                let exe = text(window, EXE);
                with(|s| s.choices.exe = exe.trim().trim_matches('"').to_owned());
                again(window);
            }
            0
        }
        WM_KEYDOWN if w == usize::from(VK_RETURN) => {
            if !BUSY.load(Ordering::Acquire) {
                act(window, What::Play);
            }
            0
        }
        WM_KEYDOWN if w == usize::from(VK_ESCAPE) => {
            let on_home = with(|s| s.tab == Tab::Home).unwrap_or(true);
            if on_home {
                // SAFETY: a message to our window.
                unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
            } else {
                switch_tab(window, Tab::Home);
            }
            0
        }
        WM_KEYDOWN if w == usize::from(b'Q') || w == usize::from(b'E') => {
            if let Some(cur) = with(|s| s.tab) {
                switch_tab(window, if w == usize::from(b'Q') { cur.prev() } else { cur.next() });
            }
            0
        }
        DONE => {
            let (code, play) = (w as u32, l == Job::Play as LPARAM);
            show(window, kept());
            refresh_cache(window);
            // SAFETY: our window.
            unsafe {
                ShowWindow(window, SW_SHOW);
                SetForegroundWindow(window);
            }
            match code {
                0 => status(window, if play { "The game has ended." } else { "Done." }),
                CANCELLED_CODE => status(window, "Cancelled."),
                u32::MAX => status(window, "Not started."),
                _ => status(window, &format!("Ended with {code:#010X}. Check logs: launcher-output.txt and the newest play log.")),
            }
            0
        }
        WM_CLOSE => {
            if BUSY.load(Ordering::Acquire) {
                let msg = if with(|s| s.progress.is_some()).unwrap_or(false) {
                    "A shader or pipeline build is running. Click CANCEL first, or wait for it to finish."
                } else {
                    "Wait until what is running has ended (or close its window)."
                };
                say(window, msg);
                return 0;
            }
            let _ = keep(&chosen(window));
            // SAFETY: our window.
            unsafe { DestroyWindow(window) };
            0
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: as the system called us.
        _ => unsafe { DefWindowProcW(window, message, w, l) },
    }
}

/// The two editable fields (shown only on the tab that owns them).
fn edits(window: HWND) {
    for (id, [x, y, w, h], size, hint) in [
        (EXE, [54, 117, 494, 18], 14, "game_scarlett_master.exe"),
        (EXTRA, [54, 474, 616, 18], 13, "VICTORY_NAME=value; VICTORY_OTHER=value"),
    ] {
        // SAFETY: a control in our window, with a font for the process's life.
        unsafe {
            let edit = CreateWindowExW(
                0,
                wide("EDIT").as_ptr(),
                wide("").as_ptr(),
                WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                px(x),
                px(y),
                px(w),
                px(h),
                window,
                id as usize as _,
                GetModuleHandleW(null()),
                null(),
            );
            let font = CreateFontW(-px(size), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            SendMessageW(edit, WM_SETFONT, font as usize, 1);
            SendMessageW(edit, EM_SETCUEBANNER, 1, wide(hint).as_ptr() as isize);
            EnableWindow(edit, 1);
        }
    }
}

/// Shows the launcher until it is closed.
pub(super) fn run() -> Result<()> {
    let mut processes = [0u32; 4];
    let mut token = 0;
    let startup = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
    // SAFETY: a buffer of that length. Started from Explorer the console is
    // ours alone, and not needed. GDI+ for the life of the process.
    unsafe {
        if GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) == 1 {
            FreeConsole();
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        DPI.store(GetDpiForSystem().max(96), Ordering::Relaxed);
        anyhow::ensure!(GdiplusStartup(&mut token, &startup, null_mut()) == Ok, "GDI+ could not be started");
    }
    let first = kept();
    let ready = if first.exe.is_empty() { "Choose the game's executable to begin." } else { "Ready." };
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
        choices: first.clone(),
        tab: Tab::Home,
        hot: None,
        selected: None,
        status: ready.to_owned(),
        cache: CacheHealth::Checking,
        progress: None,
        controls: kept_controls(),
        capture: None,
        controls_note: String::new(),
    });
    let class = wide("ReVIctoryLauncher");
    // SAFETY: a window class and frameless launcher window; messages are handled on this thread.
    unsafe {
        let instance = GetModuleHandleW(null());
        let description = WNDCLASSW {
            style: CS_DBLCLKS | CS_DROPSHADOW,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        anyhow::ensure!(RegisterClassW(&description) != 0, "the launcher's window class was refused");
        let style = WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN;
        let (w, h) = (px(WIDTH), px(HEIGHT));
        let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
        let name = wide("ReVIctory");
        let window =
            CreateWindowExW(0, class.as_ptr(), name.as_ptr(), style, x, y, w, h, null_mut(), null_mut(), instance, null());
        anyhow::ensure!(!window.is_null(), "the launcher's window could not be made");
        // Windows 11 rounded corners + dark dusk-plum border.
        let corner_round = 2i32; // DWMWCP_ROUND
        let border = colour(0x4a2968);
        DwmSetWindowAttribute(window, 33, (&raw const corner_round).cast(), 4);
        DwmSetWindowAttribute(window, 34, (&raw const border).cast(), 4);
        edits(window);
        sync_edits(window, Tab::Home);
        show(window, first);
        refresh_cache(window);
        ShowWindow(window, SW_SHOW);
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            // Return and Escape in a text field go to the window; Q/E stay free for typing.
            if message.message == WM_KEYDOWN
                && message.hwnd != window
                && (message.wParam == usize::from(VK_RETURN) || message.wParam == usize::from(VK_ESCAPE))
            {
                SendMessageW(window, WM_KEYDOWN, message.wParam, message.lParam);
                continue;
            }
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Result::Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_lies_over_anything_else_or_outside() {
        for tab in Tab::ALL {
            let visible: Vec<(usize, &Widget)> = WIDGETS
                .iter()
                .enumerate()
                .filter(|(_, w)| w.scope == Scope::Global || w.scope == Scope::Tab(tab))
                .collect();
            for (pos, &(n, a)) in visible.iter().enumerate() {
                let [x, y, w, h] = a.at;
                assert!(x >= 0 && y >= 0 && x + w <= WIDTH && y + h <= HEIGHT, "{tab:?} {:?}", a.what);
                for &(_, b) in &visible[pos + 1..] {
                    let apart = x + w <= b.at[0]
                        || b.at[0] + b.at[2] <= x
                        || y + h <= b.at[1]
                        || b.at[1] + b.at[3] <= y;
                    assert!(apart, "{tab:?}: {:?} and {:?}", a.what, b.what);
                }
                assert_eq!(under(tab, x + w / 2, y + h / 2), Some(n), "{tab:?} {:?}", a.what);
            }
        }
    }

    #[test]
    fn every_binding_has_one_row_of_the_controls_tab() {
        let mut seen = vec![0; BINDINGS.len()];
        for row in &CONTROL_ROWS {
            assert!(row.bindings.len() == 1 || row.bindings.len() == 4, "{}", row.action);
            for &b in row.bindings {
                seen[b] += 1;
            }
        }
        assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
        // A stick row's bindings are its up, down, left and right.
        for row in CONTROL_ROWS.iter().filter(|r| r.bindings.len() == 4) {
            let names: Vec<&str> = row.bindings.iter().map(|&b| BINDINGS[b].name).collect();
            for (name, dir) in names.iter().zip(DIRECTIONS) {
                assert!(name.ends_with(&dir.to_ascii_lowercase()), "{name} {dir}");
            }
        }
        // Each row's pad tag is its binding's pad input.
        for row in CONTROL_ROWS.iter().filter(|r| r.bindings.len() == 1) {
            let pad = BINDINGS[row.bindings[0]].pad.to_ascii_uppercase();
            let tag = row.tag.replace("D-PAD \u{2191}", "D-PAD UP").replace("D-PAD \u{2193}", "D-PAD DOWN");
            let tag = tag.replace("D-PAD \u{2190}", "D-PAD LEFT").replace("D-PAD \u{2192}", "D-PAD RIGHT");
            assert_eq!(pad, tag, "{}", row.action);
        }
        // The mouse look speeds: up and down through the steps, round the ends.
        assert_eq!(sens_step(1.0, false), 1.25);
        assert_eq!(sens_step(1.0, true), 0.75);
        assert_eq!(sens_step(3.0, false), 0.25);
        assert_eq!(sens_step(0.25, true), 3.0);
        assert_eq!(sens_step(1.1, false), 1.25);
        assert_eq!(sens_step(1.1, true), 1.0);
        // Left and right modifiers are told apart.
        assert_eq!(typed_key(0x10, 0x36 << 16), 0xA1);
        assert_eq!(typed_key(0x10, 0x2A << 16), 0xA0);
        assert_eq!(typed_key(0x11, 1 << 24), 0xA3);
        assert_eq!(typed_key(0x12, 0), 0xA4);
        assert_eq!(typed_key(usize::from(b'W'), 0), b'W');
    }

    #[test]
    fn every_control_has_one_row_of_the_playstation_tab() {
        let mut seen = vec![0; CONTROL_ROWS.len()];
        for row in &PS_ROWS {
            seen[row.control] += 1;
            // The same part of the pad as on the Controls tab.
            assert_eq!(row.part, CONTROL_ROWS[row.control].part, "{}", row.tag);
            assert!(!row.route.is_empty(), "{}", row.tag);
        }
        assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
        // The symbol buttons are the Xbox pad's by place: triangle Y, circle B,
        // cross A, square X.
        for (symbol, xbox) in [(Symbol::Triangle, "Y"), (Symbol::Circle, "B"), (Symbol::Cross, "A"), (Symbol::Square, "X")] {
            let row = PS_ROWS.iter().find(|r| r.symbol == Some(symbol)).unwrap();
            assert_eq!(CONTROL_ROWS[row.control].tag, xbox);
        }
    }

    #[test]
    fn a_row_takes_the_keys_pressed_for_it() {
        let mut s = State {
            choices: Choices::default(),
            tab: Tab::Controls,
            hot: None,
            selected: None,
            status: String::new(),
            cache: CacheHealth::Checking,
            progress: None,
            controls: Controls::default(),
            capture: None,
            controls_note: String::new(),
        };
        let row = |action: &str| CONTROL_ROWS.iter().position(|r| r.action == action).unwrap();
        let wait = |s: &mut State, r: usize, extra: bool| s.capture = Some(Capture { row: r, step: 0, extra, since: Instant::now() });
        let keys = |s: &State, name: &str| s.controls.keys[Controls::index(name).unwrap()].clone();

        // A stick's row takes up, down, left and right in turn.
        wait(&mut s, row("Move"), false);
        for vk in [0x26, 0x28, 0x25] {
            assert!(take_key(&mut s, vk));
            assert!(s.capture.is_some());
        }
        assert!(take_key(&mut s, 0x27));
        assert!(s.capture.is_none());
        assert_eq!([keys(&s, "move_up"), keys(&s, "move_down"), keys(&s, "move_left"), keys(&s, "move_right")], [[0x26], [0x28], [0x25], [0x27]]);
        // The arrows were the D-pad's: it has none now, and says so.
        assert!(keys(&s, "up").is_empty());
        assert!(s.controls_note.contains("taken from D-pad Right"), "{}", s.controls_note);

        // Esc cancels, F1 and keys we do not name are refused (it waits on).
        wait(&mut s, row("Aim"), false);
        assert!(!take_key(&mut s, 0x70));
        assert!(!take_key(&mut s, 0x07));
        assert!(s.capture.is_some());
        assert!(!take_key(&mut s, 0x1B));
        assert!(s.capture.is_none());
        assert_eq!(keys(&s, "lt"), [0x02]);

        // A mouse button is a key like any: a click makes it the first key
        // (in place of the first), right-click adds one after the first,
        // Delete keeps the first only, Backspace is bound as itself.
        wait(&mut s, row("Aim"), false);
        assert!(take_key(&mut s, 0x05));
        assert_eq!(keys(&s, "lt"), [0x05]);
        wait(&mut s, row("Aim"), true);
        assert!(take_key(&mut s, b'Z'));
        wait(&mut s, row("Aim"), true);
        assert!(take_key(&mut s, 0x02));
        assert_eq!(keys(&s, "lt"), [0x05, 0x02, b'Z']);
        wait(&mut s, row("Aim"), false);
        assert!(take_key(&mut s, 0x2E));
        assert_eq!(keys(&s, "lt"), [0x05]);
        wait(&mut s, row("Jump / Climb"), false);
        assert!(take_key(&mut s, 0x08));
        assert_eq!(keys(&s, "a"), [0x08, 0x0D]);
        assert!(keys(&s, "b").iter().all(|&vk| vk != 0x08));

        // A middle click puts a row's defaults back (and takes them back).
        reset_row(&mut s, row("Move"));
        assert_eq!(keys(&s, "move_left"), [b'A']);
        reset_row(&mut s, row("D-pad Up"));
        assert_eq!(keys(&s, "up"), [0x26]);
        assert_eq!(keys(&s, "move_up"), b"W");
        reset_row(&mut s, row("Crouch"));
        assert_eq!(keys(&s, "b"), [b'C', 0xA2, 0x08]);
        assert_eq!(keys(&s, "a"), [0x0D]);
    }

    #[test]
    fn values_are_gone_through() {
        let mut c = Choices::default();
        for what in [
            What::Fsr,
            What::FsrVersion,
            What::FramegenVersion,
            What::Cap,
            What::Console,
            What::Inplace,
            What::Threads,
            What::Pad,
        ] {
            let all = values(what, &c).0.len();
            for at in 0..all {
                choose(what, at, &mut c);
                assert_eq!(values(what, &c).1, at, "{what:?}");
            }
        }
        // One of the menu's own is shown, and left by the next press.
        c.cap = "20.000".into();
        assert_eq!(values(What::Cap, &c).0.last().unwrap(), "50 fps");
    }

    /// Draws `state` the way the window does, into a 32-bit DIB; with a
    /// `png` path, saves it there.
    fn render(state: &State, png: Option<&Path>) {
        // SAFETY: headless 32-bit DIB render via our exact `draw()` path; GDI+
        // is started by the caller.
        unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: WIDTH,
                    biHeight: -HEIGHT,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            assert!(!dib.is_null() && !bits.is_null());
            let old = SelectObject(dc, dib);
            SetBkMode(dc, TRANSPARENT as i32);
            let mut graphics = null_mut();
            assert_eq!(GdipCreateFromHDC(dc, &mut graphics), Ok);
            GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
            GdipSetInterpolationMode(graphics, InterpolationModeHighQualityBicubic);
            let canvas = Canvas { graphics, dc };
            draw(&canvas, state);
            GdipDeleteGraphics(graphics);
            GdiFlush();

            if let Some(path) = png {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // GDI+'s PNG encoder; 32 bits a pixel, the unused byte ignored.
                let (mut count, mut size) = (0, 0);
                assert_eq!(GdipGetImageEncodersSize(&mut count, &mut size), Ok);
                let mut room = vec![0u64; (size as usize).div_ceil(8)];
                let codecs = room.as_mut_ptr().cast::<ImageCodecInfo>();
                assert_eq!(GdipGetImageEncoders(count, size, codecs), Ok);
                let png = (0..count as usize)
                    .map(|i| &*codecs.add(i))
                    .find(|c| {
                        let mime = std::slice::from_raw_parts(c.MimeType, (0..).take_while(|&n| *c.MimeType.add(n) != 0).count());
                        String::from_utf16_lossy(mime) == "image/png"
                    })
                    .expect("GDI+ has a PNG encoder")
                    .Clsid;
                const RGB32: i32 = 0x0002_2009;
                let mut bitmap = null_mut();
                assert_eq!(GdipCreateBitmapFromScan0(WIDTH, HEIGHT, WIDTH * 4, RGB32, bits as *const u8, &mut bitmap), Ok);
                let name = wide(&path.to_string_lossy());
                let saved = GdipSaveImageToFile(bitmap.cast(), name.as_ptr(), &png, null());
                assert_eq!(saved, Ok, "{}", path.display());
                GdipDisposeImage(bitmap.cast());
            }

            SelectObject(dc, old);
            DeleteObject(dib);
            DeleteDC(dc);
            ReleaseDC(null_mut(), screen);
        }
    }

    /// `VICTORY_LAUNCHER_SHOTS=<dir>` saves each state drawn as a PNG there.
    #[test]
    fn embedded_assets_decode_and_tabs_render() {
        let mut token = 0;
        let startup = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
        // SAFETY: initialize GDI+ for headless bitmap verification.
        unsafe {
            assert_eq!(GdiplusStartup(&mut token, &startup, null_mut()), Ok);
        }
        let a = assets();
        assert_ne!(a.background, 0, "embedded background JPEG did not decode");
        assert_ne!(a.logo, 0, "embedded ReVIctory logo PNG did not decode");
        assert!(a.logo_w > 200 && a.logo_h > 100);

        let dump_dir = std::env::var_os("VICTORY_LAUNCHER_SHOTS").map(std::path::PathBuf::from);
        let shot = |name: &str| dump_dir.as_ref().map(|d| d.join(format!("{name}.png")));
        let sample = Choices {
            exe: r"C:\Games\GTA6\game_scarlett_master.exe".into(),
            fsr: 1,
            fsr4: true,
            framegen: true,
            cap: "16.667".into(),
            ..Choices::default()
        };
        let state = |tab: Tab| State {
            choices: sample.clone(),
            tab,
            hot: None,
            selected: first_inspectable(tab),
            status: "Ready.".into(),
            cache: CacheHealth::Warm(crate::launcher::CacheCounts {
                shaders_fresh: true,
                shaders_any: true,
                shaders_count: 15_000,
                used_total: 2_100,
                used_missing: 0,
                known_total: 84_000,
                known_missing: 81_900,
            }),
            progress: None,
            controls: Controls::default(),
            capture: None,
            controls_note: String::new(),
        };

        for tab in Tab::ALL {
            let name = if tab == Tab::Controls { "controls-tab".into() } else { format!("{tab:?}").to_ascii_lowercase() };
            render(&state(tab), shot(&name).as_deref());
        }

        // Also exercise the stale-cache alert and live progress bar + CANCEL
        // button paths.
        let stale = State {
            cache: CacheHealth::NeedsWork(crate::launcher::CacheCounts {
                shaders_fresh: false,
                shaders_any: true,
                shaders_count: 0,
                used_total: 2_100,
                used_missing: 1_842,
                known_total: 84_000,
                known_missing: 84_000,
            }),
            ..state(Tab::Tools)
        };
        render(&stale, shot("tools-stale").as_deref());
        let busy = State {
            selected: None,
            status: "Warming the pipelines you have used ...".into(),
            cache: CacheHealth::Checking,
            progress: Some(Progress {
                step: 2,
                steps: 2,
                title: "Warming the pipelines you have used".into(),
                done: 1_280,
                total: 2_000,
                detail: "1,280 / 2,000  \u{00b7}  420 cached, 860 compiled  \u{00b7}  14s".into(),
            }),
            ..state(Tab::Home)
        };
        render(&busy, shot("home-progress").as_deref());

        // The Controls tab: a stick row waiting for its second key, with a
        // binding left with no key and one with three; a row hovered with
        // a note of the last change.
        let mut keys = Controls::default();
        let view = Controls::index("view").unwrap();
        let a_button = Controls::index("a").unwrap();
        keys.set_first(a_button, b'M');
        keys.add_extra(a_button, 0x05);
        assert!(keys.keys[view].is_empty());
        let capture = State {
            controls: keys.clone(),
            capture: Some(Capture { row: 4, step: 1, extra: false, since: Instant::now() }),
            controls_note: "Move forward: W".into(),
            ..state(Tab::Controls)
        };
        render(&capture, shot("controls-capture").as_deref());
        let hovered = State {
            controls: keys,
            hot: WIDGETS.iter().position(|w| w.what == What::Bind(15)),
            controls_note: "Jump / Climb: M (taken from Map, which has no key now)".into(),
            ..state(Tab::Controls)
        };
        render(&hovered, shot("controls-hover").as_deref());

        // The PS5 PAD tab with the DualSense's effects on, a row hovered.
        let playstation = State {
            choices: Choices { pad: 1, ..sample.clone() },
            hot: WIDGETS.iter().position(|w| w.what == What::PsRow(12)),
            ..state(Tab::PlayStation)
        };
        render(&playstation, shot("playstation-hover").as_deref());
    }
}
