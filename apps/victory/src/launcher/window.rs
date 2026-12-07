//! The launcher's window, drawn by us (GDI+ for shapes and the picture, GDI
//! for ClearType text) in Vicity's own look: a night-dark ground over the
//! waterfront picture, quiet cards, one sunset accent (coral to orange) for
//! what is chosen and what starts, and short motion (the tab underline
//! slides, the page fades in, hovers fade, switches slide). A dock along
//! the bottom holds the status on the left and Start on the right.
//! Its first tab, Play, is what most starts need: the preset with its note,
//! what will run, the checks before a start and the last run; Picture,
//! Controls, PS5 Pad, Game & Tools and Advanced hold the rest.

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
use windows_sys::Win32::UI::Controls::{EM_SETCUEBANNER, SetWindowTheme};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OPENFILENAMEW,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, GetDpiForSystem, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, GetKeyState, ReleaseCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows_sys::Win32::UI::Shell::SHCreateMemStream;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use victory_hle::modules::gameinput::controls::{self as ctl, BINDINGS, Controls};

use super::checks::{self, Build, Display};
use super::choices::{
    CAPS, Choices, INPLACE_MODES, OUTPUTS, PADS, PREPARES, PROFILES, RT_MODES, SCRIPT_THREADS, STATS_MODES, THREAD_PROFILES, extra,
    logical_cpus, one_line, threads_for,
};
use super::presets::{self, Preset};
use super::{
    BUSY, CANCELLED_CODE, CacheHealth, Job, LastRun, Progress, REFUSED_CODE, Refusal, TITLE, cancel, fmt_elapsed,
    fmt_num, home, keep, keep_controls, kept, kept_controls, kept_preset, preparation, preset_folder, probe_cache,
    requested_adapter, runtime, start, wide, with_game,
};

/// A job is over: its exit code, and what it was.
pub(super) const DONE: u32 = WM_APP + 1;
/// Start as the Start button does (`victory launcher --start`).
const START_NOW: u32 = WM_APP + 2;
const MOUSE_LEAVE: u32 = 0x2a3;
/// The checks looked at again every few seconds while the Play tab shows.
const CHECKS_TIMER: usize = 1;
// The fields typed into (native controls over our drawing).
const EXE: i32 = 100;
const EXTRA: i32 = 101;
const VICTORY: i32 = 102;
const BLAS: i32 = 103;
const ADAPTER: i32 = 104;
const COORD: i32 = 105;
const REC_DIR: i32 = 106;
const PRESET_NAME: i32 = 107;
const FIELDS: [i32; 8] = [EXE, EXTRA, VICTORY, BLAS, ADAPTER, COORD, REC_DIR, PRESET_NAME];

const WIDTH: i32 = 1152;
const HEIGHT: i32 = 648;
const TOP_H: i32 = 52;
const BOTTOM_Y: i32 = 560;
const BOTTOM_H: i32 = HEIGHT - BOTTOM_Y;
/// The left edge of the right-hand column (checks, inspector).
const RIGHT_X: i32 = 734;

// The backdrop (an illustrated waterfront at dusk, under a night scrim) and
// the Vicity app icon (the window's icon; made by scripts/vicity-logo.ps1).
const BACKGROUND_BYTES: &[u8] = include_bytes!("../../assets/background.jpg");
const LOGO_BYTES: &[u8] = include_bytes!("../../assets/logo.png");

// Vicity's palette: violet-black night, quiet greys for text, one sunset
// accent (coral to orange) for what is chosen and what starts.
// 0xRRGGBB for GDI text; 0xAARRGGBB for GDI+ fills.
const NIGHT_RGB: u32 = 0x0e0c13;
const FIELD_RGB: u32 = 0x1b1824;
const INK: u32 = 0xf5f3f8;
const SUBTEXT: u32 = 0xc4bed0;
const DIM: u32 = 0x9890a8;
const FAINT: u32 = 0x6f6882;
const INK_DARK: u32 = 0x14101a;

const ACCENT: u32 = 0xff5c7c;
const ACCENT_SOFT: u32 = 0xff9bb0;
const ACCENT_HOT: u32 = 0xff7a93;
const ORANGE: u32 = 0xff9a3c;
const ORANGE_HOT: u32 = 0xffb468;
const GOOD: u32 = 0x5edbab;
const AMBER: u32 = 0xffbd5c;
const DANGER: u32 = 0xe5484d;

const TOP_BAR_ARGB: u32 = 0x5c08070c;
const BOTTOM_BAR_ARGB: u32 = 0x9e08070c;
const CARD_ARGB: u32 = 0x0dffffff;
const CARD_EDGE_ARGB: u32 = 0x17ffffff;
const HAIRLINE_ARGB: u32 = 0x17ffffff;
const HAIRLINE_SOFT_ARGB: u32 = 0x0fffffff;
/// The corners of cards and rows.
const RADIUS: i32 = 10;

// Motion: how long the tab underline slides and the page fades in, and how
// long a hover or a switch's knob takes (ms); the timer of its frames.
const SLIDE_MS: f32 = 260.0;
const HOVER_MS: f32 = 140.0;
const ANIM_TIMER: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Play,
    Picture,
    Controls,
    /// A PlayStation pad: what its buttons do, and the PS5 build's effects.
    PlayStation,
    Tools,
    Advanced,
}

impl Tab {
    const ALL: [Tab; 6] = [Tab::Play, Tab::Picture, Tab::Controls, Tab::PlayStation, Tab::Tools, Tab::Advanced];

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
    TabPlay,
    TabPicture,
    TabControls,
    TabPlayStation,
    TabTools,
    TabAdvanced,
    Minimize,
    Close,
    // Play tab
    Preset,
    /// A line of what will run (opens the tab it is chosen on).
    Sum(u8),
    OpenLog,
    StartAnyway,
    // Picture tab
    Fsr,
    FsrVersion,
    Output,
    Framegen,
    FramegenVersion,
    Cap,
    RayTracing,
    Borderless,
    Console,
    /// The in-game stats: off, the fps counter, the detailed stats or the
    /// stats panel.
    Stats,
    // Controls tab: a row of `CONTROL_ROWS`, and the mouse
    Bind(u8),
    // PS5 PAD tab: a row of `PS_ROWS`, and the pad effects
    PsRow(u8),
    MouseSens,
    InvertY,
    MouseLook,
    ResetControls,
    Pad,
    // Game & Tools tab
    Browse,
    Prepare,
    FootFov,
    VehicleFov,
    FirstPerson,
    SkipIntro,
    Record,
    Shaders,
    Warm,
    WarmAll,
    ToolsLogs,
    OpenRec,
    OpenPresets,
    // Advanced tab
    Fast,
    Stream,
    Soft,
    GpuOpt,
    Inplace,
    Threads,
    Log,
    Safe,
    Defaults,
    DisplayCheck,
    SavePreset,
    /// A field typed into: the native control's id.
    Field(i32),
    // Bottom launch dock
    StatusArea,
    Play,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tab,
    WinBtn,
    /// A row with `< Value >` stepping.
    Step,
    /// A row with a switch.
    Switch,
    Button,
    BottomLink,
    /// A row of the Controls tab: what a pad input does and its keys.
    Bind,
    /// A field typed into, with its label (none: the heading above names it).
    Field,
    /// The Play tab's preset selector.
    Preset,
    /// A line of the Play tab's summary.
    Summary,
}

struct Widget {
    what: What,
    scope: Scope,
    kind: Kind,
    label: &'static str,
    help: &'static str,
    at: [i32; 4],
}

/// Rows of the Picture and Game & Tools tabs (the inspector on their right).
const fn row(what: What, tab: Tab, kind: Kind, label: &'static str, y: i32, help: &'static str) -> Widget {
    Widget { what, scope: Scope::Tab(tab), kind, label, help, at: [42, y, 640, 36] }
}

/// Rows of the Advanced tab's left column.
const fn adv_row(what: What, kind: Kind, label: &'static str, y: i32, help: &'static str) -> Widget {
    Widget { what, scope: Scope::Tab(Tab::Advanced), kind, label, help, at: [42, y, 520, 36] }
}

/// Fields and rows of the Advanced tab's right column.
const fn adv_right(what: What, kind: Kind, label: &'static str, y: i32, help: &'static str) -> Widget {
    Widget { what, scope: Scope::Tab(Tab::Advanced), kind, label, help, at: [590, y, 520, 36] }
}

const fn button(what: What, scope: Scope, label: &'static str, at: [i32; 4], help: &'static str) -> Widget {
    Widget { what, scope, kind: Kind::Button, label, help, at }
}

const fn summary(i: u8, label: &'static str, help: &'static str) -> Widget {
    Widget { what: What::Sum(i), scope: Scope::Tab(Tab::Play), kind: Kind::Summary, label, help, at: [42, 278 + 32 * i as i32, 640, 30] }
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

const WIDGETS: [Widget; 103] = [
    // --- Global top bar ---
    Widget { what: What::TabPlay, scope: Scope::Global, kind: Kind::Tab, label: "Play", help: "The preset, what will run, the checks before a start and the last run.", at: [214, 12, 84, 28] },
    Widget { what: What::TabPicture, scope: Scope::Global, kind: Kind::Tab, label: "Picture", help: "Upscaling, frame generation, frame cap, ray tracing and display.", at: [300, 12, 100, 28] },
    Widget { what: What::TabControls, scope: Scope::Global, kind: Kind::Tab, label: "Controls", help: "Keyboard and mouse: which keys press which button of the game's pad, mouse look and its speed.", at: [402, 12, 108, 28] },
    Widget { what: What::TabPlayStation, scope: Scope::Global, kind: Kind::Tab, label: "PS5 Pad", help: "A DualSense or DualShock 4: what each button does, and the PS5 build's adaptive triggers, light bar and haptics.", at: [512, 12, 96, 28] },
    Widget { what: What::TabTools, scope: Scope::Global, kind: Kind::Tab, label: "Game & Tools", help: "Where the game is, what is done before each start, shaders and pipelines, folders.", at: [610, 12, 128, 28] },
    Widget { what: What::TabAdvanced, scope: Scope::Global, kind: Kind::Tab, label: "Advanced", help: "Renderer switches, the runtime build, the test setup, extra settings and saving presets.", at: [740, 12, 108, 28] },
    Widget { what: What::Minimize, scope: Scope::Global, kind: Kind::WinBtn, label: "\u{2014}", help: "Minimize launcher.", at: [1068, 12, 34, 28] },
    Widget { what: What::Close, scope: Scope::Global, kind: Kind::WinBtn, label: "\u{2715}", help: "Save settings and close launcher.", at: [1106, 12, 34, 28] },
    // --- Play tab ---
    Widget { what: What::Preset, scope: Scope::Tab(Tab::Play), kind: Kind::Preset, label: "Preset", help: "A test setup from the presets folder, or your own settings. Click (or Space, Left and Right) to go through them; right-click goes back. Changes made on the other tabs apply to this start only; the preset's file stays as it is.", at: [42, 96, 640, 44] },
    summary(0, "BUILD", "The runtime build that runs the game and prepares its shaders. Click to choose another (Advanced)."),
    summary(1, "RAY TRACING", "Off, the game's own on the processor, or the card's hardware ray tracing. Click to change it (Picture)."),
    summary(2, "PICTURE", "Upscaler, its output size and frame generation. Click to change them (Picture)."),
    summary(3, "FRAME RATE", "The game's frame cap, the console it believes it runs on, the window and the in-game stats. Click to change them (Picture)."),
    summary(4, "BEFORE START", "What is done before the game starts, with the same build and settings (Game & Tools)."),
    summary(5, "TEST SETUP", "Input recording, the measurement scripts' coordination folder and the display check (Advanced)."),
    summary(6, "RENDERER", "The renderer switches and the extra settings typed in (Advanced); the PlayStation pad effects (PS5 PAD tab)."),
    button(What::OpenLog, Scope::Tab(Tab::Play), "Open log", [742, 340, 132, 30], "Shows the last run's log in Explorer."),
    button(What::StartAnyway, Scope::Tab(Tab::Play), "Start anyway\u{2026}", [742, 502, 360, 32], "Starts although the display check refused, after one more question. A run presenting across adapters froze this PC once."),
    // --- Picture tab ---
    row(What::Fsr, Tab::Picture, Kind::Step, "Upscaler", 96, "AMD's PC upscaler in place of the game's own. Lower profiles free up the graphics card, not the processor."),
    row(What::FsrVersion, Tab::Picture, Kind::Step, "FSR version", 136, "FSR 4 where the graphics card has it, or FSR 3.1. Can also be changed in game (F1)."),
    row(What::Output, Tab::Picture, Kind::Step, "FSR output", 176, "The size the FSR upscaler makes the picture at, and the swap chain's: 4K as the console, or 1440p for a 1440p screen (the game is given Series S's video settings for it, its menus at their size). Needs the FSR upscaler."),
    row(What::Framegen, Tab::Picture, Kind::Switch, "Frame generation", 216, "A frame made between each two of the game's. Needs the FSR upscaler. Can be switched in game (F1)."),
    row(What::FramegenVersion, Tab::Picture, Kind::Step, "Generated by", 256, "FSR 4's frame generation ghosts less; FSR 3.1's is there for cards without it."),
    row(What::Cap, Tab::Picture, Kind::Step, "Frame cap", 336, "The game's frame rate. With frame generation, half the screen's refresh (30 on 60 Hz, 60 on 120 Hz) gives an even picture. Can be changed in game (F1)."),
    row(What::RayTracing, Tab::Picture, Kind::Step, "Ray tracing", 376, "The game's own ray-traced light built on the processor (about a third slower), or on the card's ray tracing hardware with the memory switches measured with it (as play-mission.ps1 -Rt hw)."),
    row(What::Borderless, Tab::Picture, Kind::Switch, "Borderless full screen", 416, "The picture over the whole screen, without a window frame."),
    row(What::Console, Tab::Picture, Kind::Step, "Console", 456, "The console the game believes it runs on: it picks its resolution and memory by it."),
    row(What::Stats, Tab::Picture, Kind::Step, "In-game stats", 496, "A small fps counter, the detailed stats (slow frames, memory) or the full stats panel in the top left corner; F3 cycles them while playing."),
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
    button(What::ResetControls, Scope::Tab(Tab::Controls), "Reset controls", [786, 472, 336, 36], "Every key and mouse setting back to its default: the game's pad layout on foot, the PC way."),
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
    Widget { what: What::Field(EXE), scope: Scope::Tab(Tab::Tools), kind: Kind::Field, label: "", help: "Where the game is (game_scarlett_master.exe). Found by itself if this program is in the game's folder.", at: [42, 96, 518, 36] },
    button(What::Browse, Scope::Tab(Tab::Tools), "Browse\u{2026}", [572, 96, 110, 36], "Where the game is. Found by itself if this program is in the game's folder."),
    row(What::Prepare, Tab::Tools, Kind::Step, "Before each start", 176, "Warms the pipelines earlier runs drew with (seconds when nothing is new; the driver keeps a cache per kind of session, and a cold one drops draws for minutes), or translates shaders first. With the runtime build and the settings of the run."),
    row(What::SkipIntro, Tab::Tools, Kind::Switch, "Skip starting intro", 216, "Skips only the game's 4K startup intro movie. In-game cutscenes, TVs, phone calls, and menu backgrounds still play normally."),
    row(What::Record, Tab::Tools, Kind::Switch, "Record inputs", 256, "Writes everything the pad, keyboard and mouse give the game to drive-<time>.txt in the recordings folder (Advanced), so the same route can be played back for measurements."),
    row(What::FirstPerson, Tab::Tools, Kind::Switch, "First-person camera", 296, "Use the native first-person camera on build 1.0.2.1. F2 toggles it during play."),
    row(What::FootFov, Tab::Tools, Kind::Step, "On-foot FOV", 336, "Stored for presets. Runtime FOV adjustment is unavailable in this draft."),
    row(What::VehicleFov, Tab::Tools, Kind::Step, "Vehicle FOV", 376, "Stored for presets. Runtime FOV adjustment is unavailable in this draft."),
    button(What::Shaders, Scope::Tab(Tab::Tools), "Translate", [42, 448, 204, 36], "Translates the game's shaders ahead of time, with the runtime build. Once after each update; may take a while."),
    button(What::Warm, Scope::Tab(Tab::Tools), "Warm used", [260, 448, 204, 36], "Compiles what you have met so far, with the runtime build and these settings, so it does not stutter next time."),
    button(What::WarmAll, Scope::Tab(Tab::Tools), "Warm all", [478, 448, 204, 36], "Compiles everything ever recorded. Long the first time; goes on where it was stopped."),
    button(What::ToolsLogs, Scope::Tab(Tab::Tools), "Open logs", [42, 518, 204, 36], "Opens the folder where run logs and launcher output are kept."),
    button(What::OpenRec, Scope::Tab(Tab::Tools), "Open recordings", [260, 518, 204, 36], "Opens the folder input recordings go to."),
    button(What::OpenPresets, Scope::Tab(Tab::Tools), "Open presets", [478, 518, 204, 36], "Opens the presets folder (%LOCALAPPDATA%\\revictory\\presets): one key=value text file a preset."),
    // --- Advanced tab ---
    adv_row(What::Fast, Kind::Switch, "Fast renderer", 96, "The renderer settings measured to save time. Recommended."),
    adv_row(What::Stream, Kind::Switch, "Larger streaming limits", 136, "The game's streaming limits raised from the console's. Recommended."),
    adv_row(What::Soft, Kind::Switch, "Software page table", 176, "Streams through a page table of ours: no freezes while driving. Recommended."),
    adv_row(What::GpuOpt, Kind::Switch, "Extra GPU optimizations", 216, "Submission-time prep (full), aggressive barrier joining, enhanced target barriers, 256 KiB VRAM buffer placement, and fast legacy-mul shaders (needs Translate + Warm Used)."),
    adv_row(What::Inplace, Kind::Step, "In-place memory", 256, "Exposes title RAM directly to the GPU (ID3D12Device13) instead of shadow-copying it. Pins up to 4 GiB of RAM up front; no shader rebuild needed."),
    adv_row(What::Threads, Kind::Step, "Worker threads", 296, "Command-list translator (thin) and host-copy refresh (wide) threads. Auto scales to your CPU core count; As play.ps1 keeps its 12 list threads and the runtime's own copy threads."),
    adv_row(What::Log, Kind::Switch, "Write a log", 336, "A log of each run in the logs folder, named as play.ps1 names its own."),
    button(What::Safe, Scope::Tab(Tab::Advanced), "Safe settings", [42, 384, 254, 32], "Turns the newer, faster ways off: the first thing to try when something is wrong."),
    button(What::Defaults, Scope::Tab(Tab::Advanced), "Restore defaults", [308, 384, 254, 32], "Everything as it is recommended. The game's place stays."),
    Widget { what: What::Field(EXTRA), scope: Scope::Tab(Tab::Advanced), kind: Kind::Field, label: "", help: "Any other settings, one NAME=value a line (or ; between them), over everything else. Only VICTORY_ names are used.", at: [42, 458, 520, 86] },
    adv_right(What::Field(VICTORY), Kind::Field, "Runs the game", 96, "Which victory*.exe runs the game, its shader translation and its pipeline warm-up: this launcher, one found next to it or the game (newest first), or a path typed or pasted."),
    adv_right(What::Field(BLAS), Kind::Field, "Geometry budget (MB)", 200, "With hardware ray tracing: the memory for its geometry (VICTORY_HW_RT_BLAS_MB). Empty: the runtime's own (about 1460 MB)."),
    adv_right(What::Field(ADAPTER), Kind::Field, "Rendering adapter", 240, "Part of the graphics card's name (or its index) the game renders on (VICTORY_D3D12_ADAPTER), e.g. RX 9070. Empty: the layer's own pick, the high-performance card."),
    adv_right(What::DisplayCheck, Kind::Switch, "Display check before start", 280, "Refuses to start where the rendering card does not own the desktop's main screen (a run like that froze this PC once). Leave it on."),
    adv_right(What::Field(COORD), Kind::Field, "Coordination folder", 360, "The measurement scripts' folder (D:\\victory-runs): no start while build-ok is there; a batch is told to stop (stop) and its run waited for; user-playing is held while the game runs. Empty: none of it."),
    adv_right(What::Field(REC_DIR), Kind::Field, "Recordings folder", 400, "Where Record inputs writes drive-<time>.txt. Empty: %LOCALAPPDATA%\\revictory\\rec."),
    Widget { what: What::Field(PRESET_NAME), scope: Scope::Tab(Tab::Advanced), kind: Kind::Field, label: "Name", help: "The name of a new preset of what is chosen now (with the note of the preset chosen, if one is).", at: [590, 480, 380, 36] },
    button(What::SavePreset, Scope::Tab(Tab::Advanced), "Save", [982, 480, 128, 36], "Saves what is chosen now as a preset in the presets folder and chooses it."),
    // --- Global bottom bar ---
    Widget { what: What::StatusArea, scope: Scope::Global, kind: Kind::BottomLink, label: "System status", help: "Click to open the Play tab (or locate the game executable).", at: [28, 572, 850, 64] },
    button(What::Play, Scope::Global, "Start", [896, 578, 228, 52], "Starts the game with what the Play tab shows. Enter does the same. This window comes back when it ends."),
];

/// Decoded GDI+ bitmaps kept for the process's life.
struct Assets {
    background: usize,
    logo: usize,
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
        let (logo, _, _) = decode_bitmap(LOGO_BYTES);
        Assets { background, logo }
    })
}

/// The measurement scripts' markers and the game processes, as last looked
/// at.
#[derive(Clone, Debug, Default)]
struct Markers {
    /// `build-ok` (none without a coordination folder).
    build: Option<bool>,
    /// `batch-running`.
    batch: Option<bool>,
    games: Vec<String>,
}

struct State {
    choices: Choices,
    /// The user's own choices (launcher.txt): shown without a preset, kept
    /// as they are while one is chosen.
    own: Choices,
    presets: Vec<Preset>,
    /// Of `presets`: the one chosen.
    preset: Option<usize>,
    /// The runtime builds the selector offers.
    builds: Vec<Build>,
    tab: Tab,
    hot: Option<usize>,
    /// Last focused/hovered setting on the active settings tab (drives both the
    /// row lit and the right-hand inspector).
    selected: Option<usize>,
    /// The selection was moved with the keyboard: it is ringed.
    keyboard: bool,
    status: String,
    cache: CacheHealth,
    progress: Option<Progress>,
    /// The Controls tab's keys and mouse settings, as in controls.txt.
    controls: Controls,
    /// A row of the Controls tab waiting for a key.
    capture: Option<Capture>,
    /// What the last change on the Controls tab did.
    controls_note: String,
    display: Option<Display>,
    markers: Markers,
    /// Why the last start did not happen.
    refusal: Option<Refusal>,
    last_run: Option<LastRun>,
    /// Motion: when the tab shown changed, and the tab before (the
    /// underline slides from it, the page fades in).
    tab_since: Option<Instant>,
    tab_from: Option<Tab>,
    /// When `hot` last changed (its highlight fades in).
    hot_since: Option<Instant>,
    /// A switch just flipped, and when (its knob slides).
    flip: Option<(What, Instant)>,
}

/// How far (0 to 1) a motion started at `since` and lasting `ms` has gone.
fn progress_of(since: Option<Instant>, ms: f32) -> f32 {
    since.map_or(1.0, |t| (elapsed_ms(t) / ms).min(1.0))
}

fn elapsed_ms(t: Instant) -> f32 {
    // (A drawing in the tests stops the clock to show a frame of motion.)
    #[cfg(test)]
    if let Some(ms) = tests::FROZEN_MS.with(std::cell::Cell::get) {
        return ms;
    }
    t.elapsed().as_secs_f32() * 1000.0
}

fn ease_out(t: f32) -> f32 {
    let t = 1.0 - t.clamp(0.0, 1.0);
    1.0 - t * t * t
}

fn lerp(a: i32, b: i32, k: f32) -> i32 {
    a + ((b - a) as f32 * k).round() as i32
}

/// `argb` with its alpha scaled by `k` (for fades).
fn fade(argb: u32, k: f32) -> u32 {
    let a = ((argb >> 24) as f32 * k.clamp(0.0, 1.0)).round() as u32;
    a << 24 | argb & 0x00ff_ffff
}

impl State {
    fn new(choices: Choices, tab: Tab) -> State {
        State {
            own: choices.clone(),
            choices,
            presets: Vec::new(),
            preset: None,
            builds: Vec::new(),
            tab,
            hot: None,
            selected: None,
            keyboard: false,
            status: String::new(),
            cache: CacheHealth::Checking,
            progress: None,
            controls: Controls::default(),
            capture: None,
            controls_note: String::new(),
            display: None,
            markers: Markers::default(),
            refusal: None,
            last_run: None,
            tab_since: None,
            tab_from: None,
            hot_since: None,
            flip: None,
        }
    }

    fn tab_k(&self) -> f32 {
        progress_of(self.tab_since, SLIDE_MS)
    }

    fn hot_k(&self) -> f32 {
        progress_of(self.hot_since, HOVER_MS)
    }

    /// How far the knob of switch `what` has slid since it flipped.
    fn flip_k(&self, what: What) -> f32 {
        match self.flip {
            Some((w, since)) if w == what => progress_of(Some(since), HOVER_MS * 1.4),
            _ => 1.0,
        }
    }

    /// Whether something still moves (the window wants more frames).
    fn moving(&self) -> bool {
        self.tab_k() < 1.0 || self.hot_k() < 1.0 || self.flip.is_some_and(|(w, _)| self.flip_k(w) < 1.0)
    }

    fn preset(&self) -> Option<&Preset> {
        self.preset.and_then(|i| self.presets.get(i))
    }

    /// What the chosen preset runs, before any change here.
    fn preset_choices(&self) -> Option<Choices> {
        self.preset().map(|p| with_game(p, &self.own))
    }

    /// The user's own choices as they are now.
    fn own_now(&self) -> Choices {
        if self.preset.is_some() { self.own.clone() } else { self.choices.clone() }
    }

    /// What differs from the chosen preset.
    fn changes(&self) -> Vec<String> {
        self.preset_choices().map(|base| presets::differences(&base, &self.choices)).unwrap_or_default()
    }

    /// The runtime build chosen, as the selector lists it (or as typed).
    fn build(&self) -> Option<Build> {
        let wanted = runtime(&self.choices).ok()?;
        if let Some(b) = self.builds.iter().find(|b| b.path == wanted) {
            return Some(b.clone());
        }
        let date = std::fs::metadata(&wanted).and_then(|m| m.modified()).ok().map(checks::date_text).unwrap_or_default();
        Some(Build { path: wanted, date, own: false })
    }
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
        w.scope == Scope::Tab(tab) && matches!(w.kind, Kind::Step | Kind::Switch | Kind::Button | Kind::Preset)
    })
}

/// Whether the keyboard can move to it.
fn focusable(kind: Kind) -> bool {
    matches!(kind, Kind::Step | Kind::Switch | Kind::Button | Kind::Field | Kind::Preset | Kind::Summary | Kind::Bind)
}

/// The texts a [`Kind::Step`] goes through, and which is shown.
fn values(what: What, c: &Choices) -> (Vec<String>, usize) {
    let fixed = |names: &[&str], at: usize| (names.iter().map(|n| (*n).to_owned()).collect(), at);
    match what {
        What::FootFov => fixed(victory_core::camera::FOOT, c.foot_fov),
        What::VehicleFov => fixed(victory_core::camera::VEHICLE, c.vehicle_fov),
        What::Fsr => fixed(&PROFILES.map(|(_, name)| name), c.fsr),
        What::FsrVersion => fixed(&["FSR 4", "FSR 3.1"], usize::from(!c.fsr4)),
        What::FramegenVersion => fixed(&["FSR 4", "FSR 3.1"], usize::from(c.framegen_3)),
        What::Output => fixed(&OUTPUTS.map(|(_, name)| name), c.output.min(OUTPUTS.len() - 1)),
        What::Console => fixed(&["Xbox Series X", "Xbox Series S"], usize::from(c.series_s)),
        What::Inplace => fixed(&INPLACE_MODES, usize::from(c.inplace.min(2))),
        What::Pad => fixed(&PADS.map(|(_, name)| name), usize::from(c.pad).min(PADS.len() - 1)),
        What::RayTracing => fixed(&RT_MODES.map(|(_, name)| name), usize::from(c.rt).min(RT_MODES.len() - 1)),
        What::Stats => fixed(&STATS_MODES.map(|(_, name)| name), usize::from(c.stats).min(STATS_MODES.len() - 1)),
        What::Prepare => fixed(&PREPARES.map(|(_, name)| name), usize::from(c.prepare).min(PREPARES.len() - 1)),
        What::Threads => {
            let cpus = logical_cpus();
            let names: Vec<String> = THREAD_PROFILES
                .iter()
                .enumerate()
                .map(|(i, (_, label))| {
                    if i == SCRIPT_THREADS {
                        return format!("{label} (12 thin)");
                    }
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
        What::FootFov => c.foot_fov = at.min(victory_core::camera::FOOT.len() - 1),
        What::VehicleFov => c.vehicle_fov = at.min(victory_core::camera::VEHICLE.len() - 1),
        What::Fsr => c.fsr = at.min(PROFILES.len() - 1),
        What::FsrVersion => c.fsr4 = at == 0,
        What::FramegenVersion => c.framegen_3 = at == 1,
        What::Output => c.output = at.min(OUTPUTS.len() - 1),
        What::Console => c.series_s = at == 1,
        What::Inplace => c.inplace = at.min(2) as u8,
        What::Pad => c.pad = at.min(PADS.len() - 1) as u8,
        What::RayTracing => c.rt = at.min(RT_MODES.len() - 1) as u8,
        What::Stats => c.stats = at.min(STATS_MODES.len() - 1) as u8,
        What::Prepare => c.prepare = at.min(PREPARES.len() - 1) as u8,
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
        What::Fast => &mut c.fast,
        What::Stream => &mut c.stream,
        What::Soft => &mut c.soft,
        What::Log => &mut c.log,
        What::GpuOpt => &mut c.gpu_opt,
        What::FirstPerson => &mut c.first_person,
        What::SkipIntro => &mut c.skip_intro,
        What::Record => &mut c.record,
        What::DisplayCheck => &mut c.display_check,
        _ => return None,
    })
}

/// Whether it can be used: some need the upscaler, some nothing running
/// (except `Play`, which acts as `CANCEL` while a build/warm progress job
/// runs), some only show with what they act on.
fn usable(what: What, s: &State) -> bool {
    let c = &s.choices;
    let busy = BUSY.load(Ordering::Acquire);
    match what {
        What::Fsr => !c.series_s,
        What::FsrVersion | What::Framegen | What::Output => !c.series_s && c.fsr != 0,
        What::FramegenVersion => !c.series_s && c.fsr != 0 && c.framegen,
        What::Threads => c.fast,
        What::Play => !busy || s.progress.is_some(),
        What::Shaders | What::Warm | What::WarmAll | What::Preset | What::SavePreset => !busy,
        What::StartAnyway => !busy && s.refusal.as_ref().is_some_and(|r| r.display),
        What::OpenLog => s.last_run.as_ref().is_some_and(|r| r.log.is_some()),
        _ => true,
    }
}

fn cache_summary(health: CacheHealth) -> (String, u32) {
    match health {
        CacheHealth::Checking => ("Checking cache...".into(), SUBTEXT),
        CacheHealth::Unknown => ("Not known for this runtime build".into(), DIM),
        CacheHealth::Cold => ("Cache empty â€” run Translate, then Warm Used".into(), AMBER),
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
            (false, false) => ("Up to date".into(), GOOD),
        },
        CacheHealth::Warm(c) => {
            if c.used_total > 0 {
                (format!("Up to date  \u{00b7}  {} used pipelines warm", fmt_num(c.used_total)), GOOD)
            } else {
                (format!("Shaders up to date ({})", fmt_num(c.shaders_count)), GOOD)
            }
        }
    }
}

/// The file name of a path.
fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// The lines of the Play tab's "what will run", in the order of its
/// [`What::Sum`] rows.
fn summary_lines(s: &State) -> [String; 7] {
    let c = &s.choices;
    let build = s.build().map_or_else(
        || "?".to_owned(),
        |b| {
            let own = if b.own { "  (this launcher)" } else { "" };
            let missing = if b.path.is_file() { "" } else { "  \u{00b7}  NOT FOUND" };
            format!("{}  \u{00b7}  {}{own}{missing}", file_name(&b.path), b.date)
        },
    );
    let rt = match c.rt {
        2 => {
            let budget = if c.blas_mb.trim().is_empty() { String::new() } else { format!("  \u{00b7}  geometry {} MB", c.blas_mb.trim()) };
            format!("Hardware (the card's)  \u{00b7}  with the memory switches{budget}")
        }
        1 => "The game's own, on the processor  \u{00b7}  about a third slower".into(),
        _ => "Off".into(),
    };
    let fsr_on = c.fsr != 0 && !c.series_s;
    let picture = if fsr_on {
        let version = if c.fsr4 { "FSR 4" } else { "FSR 3.1" };
        let profile = PROFILES.get(c.fsr).map_or("", |(k, _)| *k);
        let out = OUTPUTS.get(c.output).map_or("", |(k, _)| *k);
        let fg = if c.framegen { format!("frame generation on ({})", if c.framegen_3 { "FSR 3.1" } else { "FSR 4" }) } else { "no frame generation".into() };
        format!("{version} {profile} to {out}  \u{00b7}  {fg}")
    } else {
        "The game's own upscaler  \u{00b7}  no frame generation".into()
    };
    let (caps, at) = values(What::Cap, c);
    let cap = caps.get(at).cloned().unwrap_or_default();
    let shown = if fsr_on && c.framegen { format!(" (about twice shown)") } else { String::new() };
    let stats = match c.stats {
        1 => "  \u{00b7}  fps counter",
        2 => "  \u{00b7}  detailed stats",
        3 => "  \u{00b7}  stats panel",
        _ => "",
    };
    let rate = format!(
        "{cap}{shown}  \u{00b7}  {}  \u{00b7}  {}{stats}",
        if c.series_s { "Series S" } else { "Series X" },
        if c.borderless { "borderless" } else { "window" }
    );
    let before = match c.prepare {
        0 => "Nothing".into(),
        _ => format!("{}  \u{00b7}  {}", PREPARES[usize::from(c.prepare).min(2)].1, cache_summary(s.cache).0),
    };
    let mut test = Vec::new();
    if c.record {
        let dir = if c.rec_dir.trim().is_empty() { "%LOCALAPPDATA%\\revictory\\rec".to_owned() } else { c.rec_dir.trim().to_owned() };
        test.push(format!("inputs recorded to {dir}"));
    }
    if !c.coordination_dir.trim().is_empty() {
        test.push(format!("coordination {}", c.coordination_dir.trim()));
    }
    test.push(if c.display_check { "display check on".into() } else { "display check OFF".into() });
    if !c.adapter.trim().is_empty() {
        test.push(format!("adapter \"{}\"", c.adapter.trim()));
    }
    let mut renderer = vec![if c.safe() { "Safe settings".to_owned() } else { "Fast renderer".to_owned() }];
    if c.pad != 0 {
        renderer.push(format!("{} effects", PADS[usize::from(c.pad).min(2)].1));
    }
    let extras = extra(&c.extra).len();
    renderer.push(match extras {
        0 => "no extra settings".into(),
        1 => "1 extra setting".into(),
        n => format!("{n} extra settings"),
    });
    if c.skip_intro {
        renderer.push("intro skipped".into());
    }
    [build, rt, picture, rate, before, test.join("  \u{00b7}  "), renderer.join("  \u{00b7}  ")]
}

/// The tab a summary line is chosen on.
fn summary_tab(i: u8) -> Tab {
    match i {
        1..=3 => Tab::Picture,
        4 => Tab::Tools,
        _ => Tab::Advanced,
    }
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

    /// A rounded box filled from its top left `tl` to its bottom right `br`.
    fn gradient_round_diag(&self, at: [i32; 4], radius: i32, tl: u32, br: u32) {
        self.path(at, radius, |path| {
            let [x, y, w, h] = at.map(|v| px(v) as f32);
            let (from, to) = (PointF { X: x - 0.5, Y: y - 0.5 }, PointF { X: x + w + 0.5, Y: y + h + 0.5 });
            let mut brush = null_mut();
            // SAFETY: a brush of ours on a live canvas.
            unsafe {
                GdipCreateLineBrush(&from, &to, tl, br, WrapModeTileFlipXY, &mut brush);
                GdipFillPath(self.graphics, brush.cast(), path);
                GdipDeleteBrush(brush.cast());
            }
        });
    }

    /// A stroke through `pts` (logical, fractions allowed), with round ends
    /// and joins.
    fn polyline(&self, pts: &[(f32, f32)], width: f32, argb: u32) {
        let scale = DPI.load(Ordering::Relaxed) as f32 / 96.0;
        let poly: Vec<PointF> = pts.iter().map(|&(x, y)| PointF { X: x * scale, Y: y * scale }).collect();
        let mut pen = null_mut();
        // SAFETY: a pen of ours on a live canvas, `poly.len()` points.
        unsafe {
            GdipCreatePen1(argb, width * scale, UnitPixel, &mut pen);
            GdipSetPenStartCap(pen, LineCapRound);
            GdipSetPenEndCap(pen, LineCapRound);
            GdipSetPenLineJoin(pen, LineJoinRound);
            GdipDrawLines(self.graphics, pen, poly.as_ptr(), poly.len() as i32);
            GdipDeletePen(pen);
        }
    }

    /// A small chevron, `â€¹` or `â€º`, round (cx, cy).
    fn chevron(&self, cx: i32, cy: i32, left: bool, argb: u32) {
        let (x, y) = (cx as f32, cy as f32);
        let d = if left { 2.2 } else { -2.2 };
        self.polyline(&[(x + d, y - 4.5), (x - d, y), (x + d, y + 4.5)], 1.6, argb);
    }

    /// Soft light round a rounded box: widening rings of `argb`.
    fn glow(&self, at: [i32; 4], radius: i32, argb: u32) {
        let [x, y, w, h] = at;
        for (grow, k) in [(10, 0.22), (6, 0.4), (3, 0.65)] {
            self.round_argb([x - grow, y - grow + 2, w + 2 * grow, h + 2 * grow], radius + grow, fade(argb, k));
        }
    }

    /// A soft round glow of `center_argb`, fading out to its edge.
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
                let surround = [center_argb & 0x00ff_ffff];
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
        self.polygon_argb(&pts, argb);
    }

    fn polygon_argb(&self, pts: &[(f32, f32)], argb: u32) {
        let scale = DPI.load(Ordering::Relaxed) as f32 / 96.0;
        let poly: Vec<PointF> = pts.iter().map(|&(x, y)| PointF { X: x * scale, Y: y * scale }).collect();
        let mut brush = null_mut();
        // SAFETY: a polygon of `poly.len()` points on a live canvas.
        unsafe {
            GdipCreateSolidFill(argb, &mut brush);
            GdipFillPolygon(self.graphics, brush.cast(), poly.as_ptr(), poly.len() as i32, FillModeAlternate);
            GdipDeleteBrush(brush.cast());
        }
    }

    /// The Vicity monogram, filled, `h` tall from its top left (x, y): a V
    /// split down its middle by a seam, and an I (1.41 h wide in all).
    fn monogram(&self, x: f32, y: f32, h: f32, argb: u32) {
        let p = |dx: f32, dy: f32| (x + dx * h, y + dy * h);
        self.polygon_argb(&[p(0.0, 0.0), p(0.316, 0.0), p(0.486, 0.349), p(0.486, 1.0)], argb);
        self.polygon_argb(&[p(1.028, 0.0), p(0.712, 0.0), p(0.542, 0.349), p(0.542, 1.0)], argb);
        self.polygon_argb(&[p(1.127, 0.0), p(1.406, 0.0), p(1.406, 1.0), p(1.127, 1.0)], argb);
    }

    /// The app icon, `size` square at (x, y): the monogram on a sunset tile.
    fn tile(&self, x: i32, y: i32, size: i32) {
        let at = [x, y, size, size];
        let radius = (size as f32 * 0.27).round() as i32;
        self.gradient_round_diag(at, radius, 0xff00_0000 | 0xff4d7e, 0xff00_0000 | ORANGE);
        // A light from the top.
        self.path(at, radius, |path| {
            // SAFETY: a clip of ours, reset at once after one fill.
            unsafe {
                GdipSetClipPath(self.graphics, path, CombineModeReplace);
                self.gradient_v_argb([x, y, size, size * 55 / 100], 0x30ffffff, 0x00ffffff);
                GdipResetClip(self.graphics);
            }
        });
        self.stroke_round_argb(at, radius, 1.0, 0x30ffffff);
        let s = size as f32;
        self.monogram(x as f32 + s * 0.174, y as f32 + s * 0.268, s * 0.4637, 0xff00_0000 | INK_DARK);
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
        What::TabPlay => Some(Tab::Play),
        What::TabPicture => Some(Tab::Picture),
        What::TabControls => Some(Tab::Controls),
        What::TabPlayStation => Some(Tab::PlayStation),
        What::TabTools => Some(Tab::Tools),
        What::TabAdvanced => Some(Tab::Advanced),
        _ => None,
    }
}

/// Where the underline of `tab` goes: under its label, as wide as it.
fn underline_of(c: &Canvas, tab: Tab) -> (i32, i32) {
    let Some(w) = WIDGETS.iter().find(|w| tab_of(w.what) == Some(tab)) else { return (0, 0) };
    let tw = c.text_width(w.label, 13, 700);
    (w.at[0] + (w.at[2] - tw) / 2, tw)
}

fn draw_top_bar(c: &Canvas, s: &State) {
    c.fill_rect_argb([0, 0, WIDTH, TOP_H], TOP_BAR_ARGB);
    c.line_argb(0, TOP_H, WIDTH, TOP_H, 1.0, HAIRLINE_ARGB);

    // The app icon, the name and the version.
    c.tile(20, 13, 26);
    c.text("Vicity", [56, 12, 70, 28], 16, 700, INK, LINE);
    let name_w = c.text_width("Vicity", 16, 700);
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    let chip = [56 + name_w + 8, 18, c.text_width(version, 10, 600) + 14, 17];
    c.round_argb(chip, 8, 0x14ffffff);
    c.text(version, chip, 10, 600, DIM, LINE | DT_CENTER);

    let hot_k = ease_out(s.hot_k());
    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Global || w.at[1] >= TOP_H {
            continue;
        }
        let hot = s.hot == Some(n);
        match w.kind {
            Kind::Tab => {
                let selected = tab_of(w.what) == Some(s.tab);
                if hot && !selected {
                    c.round_argb([w.at[0] + 4, w.at[1], w.at[2] - 8, w.at[3]], 8, fade(0x12ffffff, hot_k));
                }
                let col = if selected { INK } else if hot { 0xe4dfec } else { DIM };
                c.text(w.label, w.at, 13, if selected { 700 } else { 600 }, col, LINE | DT_CENTER);
            }
            Kind::WinBtn => {
                if hot {
                    let fill = if w.what == What::Close { 0xff00_0000 | DANGER } else { 0x1affffff };
                    c.round_argb(w.at, 8, fade(fill, hot_k));
                }
                let col = 0xff00_0000 | if hot { INK } else { SUBTEXT };
                let (mx, my) = ((w.at[0] * 2 + w.at[2]) as f32 / 2.0, (w.at[1] * 2 + w.at[3]) as f32 / 2.0);
                if w.what == What::Close {
                    c.polyline(&[(mx - 4.5, my - 4.5), (mx + 4.5, my + 4.5)], 1.4, col);
                    c.polyline(&[(mx - 4.5, my + 4.5), (mx + 4.5, my - 4.5)], 1.4, col);
                } else {
                    c.polyline(&[(mx - 5.5, my), (mx + 5.5, my)], 1.4, col);
                }
            }
            _ => {}
        }
    }

    // The tab shown is underlined in the accent; the line slides over from
    // the last tab.
    let (tx, tw) = underline_of(c, s.tab);
    let (x, w) = match s.tab_from {
        Some(from) if s.tab_k() < 1.0 => {
            let (fx, fw) = underline_of(c, from);
            let k = ease_out(s.tab_k());
            (lerp(fx, tx, k), lerp(fw, tw, k))
        }
        _ => (tx, tw),
    };
    c.gradient_h_argb([x, TOP_H - 3, w, 3], 2, 0xff00_0000 | ACCENT, 0xff00_0000 | ORANGE);
}

/// A section heading: small capitals, quiet.
fn heading(c: &Canvas, text: &str, x: i32, y: i32, w: i32) {
    c.text(text, [x, y, w, 22], 11, 700, DIM, LINE);
}

/// A card: the quiet raised surface a group sits on.
fn card(c: &Canvas, at: [i32; 4]) {
    c.round_argb(at, RADIUS, CARD_ARGB);
    c.stroke_round_argb(at, RADIUS, 1.0, CARD_EDGE_ARGB);
}

/// The keyboard's ring round a widget it moved to.
fn focus_ring(c: &Canvas, s: &State, n: usize) {
    if s.keyboard && s.selected == Some(n) {
        let [x, y, w, h] = WIDGETS[n].at;
        c.stroke_round_argb([x - 3, y - 3, w + 6, h + 6], RADIUS, 1.6, 0xe000_0000 | ACCENT);
    }
}

/// A plain button: `on` (usable), its hover (how far faded in), and whether
/// it asks to be pressed (amber).
fn draw_button(c: &Canvas, at: [i32; 4], label: &str, on: bool, hover: Option<f32>, warn: bool) {
    let (fill, border, fg) = if !on {
        (0x08ffffff, HAIRLINE_SOFT_ARGB, FAINT)
    } else if warn {
        (0x1f00_0000 | AMBER, 0x8000_0000 | AMBER, AMBER)
    } else {
        (0x12ffffff, 0x24ffffff, INK)
    };
    c.round_argb(at, 8, fill);
    c.stroke_round_argb(at, 8, 1.0, border);
    if let Some(k) = hover.filter(|_| on) {
        c.round_argb(at, 8, fade(0x16ffffff, k));
        c.stroke_round_argb(at, 8, 1.0, fade(0x40ffffff, k));
    }
    c.text(label, at, 12, 600, fg, LINE | DT_CENTER);
}

/// A switch's track and knob at `track` (38 x 20); `k` how far the knob
/// has slid since the last flip.
fn draw_toggle(c: &Canvas, track: [i32; 4], set: bool, on: bool, k: f32) {
    let k = ease_out(k);
    // How far toward "on" the knob is.
    let at = if set { k } else { 1.0 - k };
    let dim = if on { 1.0 } else { 0.4 };
    c.round_argb(track, 10, fade(0x1fffffff, dim));
    c.stroke_round_argb(track, 10, 1.0, fade(0x2cffffff, dim));
    if at > 0.0 {
        c.path(track, 10, |path| {
            let [x, y, w, _] = track.map(|v| px(v) as f32);
            let (from, to) = (PointF { X: x - 0.5, Y: y }, PointF { X: x + w + 0.5, Y: y });
            let mut brush = null_mut();
            // SAFETY: a brush of ours on a live canvas.
            unsafe {
                GdipCreateLineBrush(&from, &to, fade(0xff00_0000 | ACCENT, at * dim), fade(0xff00_0000 | ORANGE, at * dim), WrapModeTileFlipXY, &mut brush);
                GdipFillPath(c.graphics, brush.cast(), path);
                GdipDeleteBrush(brush.cast());
            }
        });
    }
    let (left, right) = (track[0] + 10, track[0] + track[2] - 10);
    let kx = lerp(left, right, at);
    let ky = track[1] + track[3] / 2;
    c.circle_argb(kx, ky + 1, 8, 0x38000000);
    c.circle_argb(kx, ky, 7, fade(0xffffffff, if on { 1.0 } else { 0.6 }));
}

/// A stepper's place among its values: dots for a few, "3 / 12" for many,
/// ending at `right`.
fn draw_steps(c: &Canvas, at: usize, len: usize, right: i32, cy: i32, lit: bool) {
    if len <= 6 {
        let mut x = right - 8 * (len as i32 - 1);
        for i in 0..len {
            if i == at {
                c.circle_argb(x, cy, 3, 0xff00_0000 | ACCENT);
            } else {
                c.circle_argb(x, cy, 2, if lit { 0x60ffffff } else { 0x40ffffff });
            }
            x += 8;
        }
    } else {
        c.text(&format!("{} / {len}", at + 1), [right - 44, cy - 10, 48, 20], 11, 600, FAINT, LINE | DT_RIGHT);
    }
}

/// The two arrows of a stepper or the preset selector, at the right end
/// of `at` (where a click on the left one steps back).
fn draw_arrows(c: &Canvas, at: [i32; 4], argb: u32, boxed: bool) {
    let [x, y, w, h] = at;
    let cy = y + h / 2;
    if boxed {
        c.round_argb([x + w - 51, cy - 12, 22, 24], 6, 0x10ffffff);
        c.round_argb([x + w - 27, cy - 12, 22, 24], 6, 0x10ffffff);
    }
    c.chevron(x + w - 40, cy, true, argb);
    c.chevron(x + w - 16, cy, false, argb);
}

fn draw_play(c: &Canvas, s: &State) {
    let hot_k = ease_out(s.hot_k());

    // Left: the preset, its note, and what will run.
    heading(c, "PRESET", 42, 70, 300);
    let count = s.presets.len();
    let found = match count {
        0 => "none yet in %LOCALAPPDATA%\\revictory\\presets".to_owned(),
        1 => "1 in %LOCALAPPDATA%\\revictory\\presets".to_owned(),
        n => format!("{n} in %LOCALAPPDATA%\\revictory\\presets"),
    };
    c.text(&found, [300, 70, 382, 22], 11, 400, FAINT, LINE | DT_RIGHT);
    let changes = s.changes();
    let preset = s.preset();
    let note = match preset {
        Some(p) if !p.note.trim().is_empty() => p.note.trim().to_owned(),
        Some(_) => "This preset has no note (note= in its file).".to_owned(),
        None => "Your own settings, as chosen on the other tabs. They are kept when you start or close the launcher.".to_owned(),
    };
    let wrapped = DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS;
    c.text(&note, [46, 148, 632, 50], 13, 400, if preset.is_some() { SUBTEXT } else { DIM }, wrapped);
    let mut warn = Vec::new();
    if !changes.is_empty() {
        warn.push(format!("Changed here (the preset's file stays as it is): {}.", changes.join("; ")));
    }
    if let Some(p) = preset.filter(|p| !p.unknown.is_empty()) {
        warn.push(format!("Not understood in its file (left out): {}.", p.unknown.join(", ")));
    }
    if !warn.is_empty() {
        c.text(&warn.join(" "), [46, 200, 632, 44], 12, 600, AMBER, wrapped);
    }
    heading(c, "WHAT WILL RUN", 42, 252, 300);
    c.text("Click a line to change it", [300, 252, 382, 22], 11, 400, FAINT, LINE | DT_RIGHT);
    card(c, [34, 274, 656, 32 * 7 + 8]);
    let lines = summary_lines(s);

    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(Tab::Play) {
            continue;
        }
        let on = usable(w.what, s);
        let hot = on && s.hot == Some(n);
        let [x, y, wide, h] = w.at;
        match w.kind {
            Kind::Preset => {
                let lit = hot || (s.keyboard && s.selected == Some(n));
                c.round_argb(w.at, RADIUS, 0x12ffffff);
                c.stroke_round_argb(w.at, RADIUS, 1.0, 0x26ffffff);
                if lit {
                    c.stroke_round_argb(w.at, RADIUS, 1.5, fade(0xc000_0000 | ACCENT, if hot { hot_k } else { 1.0 }));
                }
                // A sunset dot: a preset is chosen (grey: my own settings).
                let (cx, cy) = (x + 20, y + h / 2);
                if preset.is_some() {
                    c.circle_argb(cx, cy, 8, 0x3000_0000 | ACCENT);
                    c.circle_argb(cx, cy, 4, 0xff00_0000 | ACCENT);
                } else {
                    c.circle_argb(cx, cy, 4, 0xff00_0000 | FAINT);
                }
                let (name, col) = match preset {
                    Some(p) => (p.name.clone(), INK),
                    None => ("My own settings".to_owned(), SUBTEXT),
                };
                let name_w = c.text_width(&name, 16, 700).min(wide - 240);
                c.text(&name, [x + 38, y, name_w + 4, h], 16, 700, col, LINE);
                if !changes.is_empty() {
                    let chip = [x + 38 + name_w + 14, y + 12, c.text_width("Changed", 11, 700) + 20, 20];
                    c.round_argb(chip, 10, 0x2400_0000 | AMBER);
                    c.text("Changed", chip, 11, 700, AMBER, LINE | DT_CENTER);
                }
                let at = s.preset.map_or(0, |i| i + 1);
                c.text(&format!("{} / {}", at + 1, count + 1), [x + wide - 122, y, 60, h], 12, 600, FAINT, LINE | DT_RIGHT);
                draw_arrows(c, w.at, 0xff00_0000 | if on { INK } else { FAINT }, true);
                focus_ring(c, s, n);
            }
            Kind::Summary => {
                let i = match w.what {
                    What::Sum(i) => usize::from(i),
                    _ => 0,
                };
                if i + 1 < lines.len() {
                    c.line_argb(x + 10, y + h + 1, x + wide - 10, y + h + 1, 1.0, HAIRLINE_SOFT_ARGB);
                }
                if hot {
                    c.round_argb([x - 2, y, wide + 4, h], 7, fade(0x12ffffff, hot_k));
                    c.chevron(x + wide - 9, y + h / 2, false, fade(0xff00_0000 | SUBTEXT, hot_k));
                }
                c.text(w.label, [x + 12, y, 138, h], 11, 700, DIM, LINE);
                let missing = i == 0 && lines[0].contains("NOT FOUND") || i == 5 && !s.choices.display_check;
                c.text(&lines[i], [x + 152, y, wide - 168, h], 13, 600, if missing { AMBER } else { INK }, LINE);
                focus_ring(c, s, n);
            }
            Kind::Button if w.what == What::StartAnyway => {}
            Kind::Button => {
                if !on {
                    continue;
                }
                draw_button(c, w.at, w.label, on, hot.then_some(hot_k), false);
                focus_ring(c, s, n);
            }
            _ => {}
        }
    }

    // Right: the checks, the last run, and why a start was refused.
    let x = RIGHT_X;
    let w = WIDTH - x - 42;
    heading(c, "CHECKS BEFORE START", x, 70, w);
    let display = match (&s.display, s.choices.display_check) {
        (_, false) => ("check off".to_owned(), DIM),
        (Some(d), true) => (d.short(), if d.fine() { GOOD } else { AMBER }),
        (None, true) => ("looking...".to_owned(), SUBTEXT),
    };
    let build = match s.markers.build {
        None => ("no coordination folder".to_owned(), DIM),
        Some(true) => ("a build is running".to_owned(), AMBER),
        Some(false) => ("none running".to_owned(), GOOD),
    };
    let runs = if !s.markers.games.is_empty() {
        (format!("{} runs: Start waits", s.markers.games.join(", ")), AMBER)
    } else if s.markers.batch == Some(true) {
        ("batch marked running".to_owned(), AMBER)
    } else {
        ("none".to_owned(), GOOD)
    };
    let shaders = match s.cache {
        CacheHealth::Checking => ("checking...".to_owned(), SUBTEXT),
        CacheHealth::Unknown => ("not known for this build".to_owned(), DIM),
        CacheHealth::Cold => ("cache empty".to_owned(), AMBER),
        CacheHealth::NeedsWork(k) if !k.shaders_fresh => ("shaders out of date".to_owned(), AMBER),
        CacheHealth::NeedsWork(k) => (format!("{} pipelines to warm", fmt_num(k.used_missing)), AMBER),
        CacheHealth::Warm(_) => ("up to date".to_owned(), GOOD),
    };
    let game = if Path::new(&s.choices.exe).is_file() {
        (file_name(Path::new(&s.choices.exe)), GOOD)
    } else {
        ("not chosen (Game & Tools)".to_owned(), AMBER)
    };
    card(c, [x - 8, 92, w + 16, 5 * 28 + 8]);
    for (i, (label, (value, col))) in
        [("DISPLAY", display), ("BUILD", build), ("MEASUREMENT", runs), ("SHADER CACHE", shaders), ("GAME", game)].into_iter().enumerate()
    {
        let y = 96 + 28 * i as i32;
        if i > 0 {
            c.line_argb(x + 2, y, x + w - 2, y, 1.0, HAIRLINE_SOFT_ARGB);
        }
        c.circle_argb(x + 8, y + 14, 7, 0x2800_0000 | col);
        c.circle_argb(x + 8, y + 14, 3, 0xff00_0000 | col);
        c.text(label, [x + 22, y + 1, 106, 26], 11, 700, DIM, LINE);
        c.text(&value, [x + 128, y + 1, w - 134, 26], 12, 600, col, LINE | DT_RIGHT);
    }

    heading(c, "LAST RUN", x, 252, w);
    card(c, [x - 8, 274, w + 16, 108]);
    match &s.last_run {
        Some(r) => {
            let how = match r.code {
                0 => "ended normally".to_owned(),
                CANCELLED_CODE => "closed".to_owned(),
                u32::MAX => "not started".to_owned(),
                code => format!("ended with {code:#010X}"),
            };
            let fps = r.median_fps.map_or_else(String::new, |f| format!("  \u{00b7}  median {f:.1} fps"));
            c.text(&format!("{}{fps}  \u{00b7}  {how}", fmt_elapsed(r.secs)), [x + 8, 282, w - 16, 22], 13, 600, if r.code == 0 { INK } else { AMBER }, LINE);
            let log = r.log.as_ref().map_or_else(|| "No log (Write a log is off).".to_owned(), |l| l.display().to_string());
            c.text(&log, [x + 8, 304, w - 16, 34], 11, 400, FAINT, DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS);
        }
        None => {
            c.text(
                "No run since the launcher was opened. After one: how long it ran, its median frame rate and its log.",
                [x + 8, 284, w - 16, 52],
                12,
                400,
                DIM,
                DT_WORDBREAK,
            );
        }
    }

    match &s.refusal {
        Some(r) => {
            let panel = [x - 8, 394, w + 16, 150];
            c.round_argb(panel, RADIUS, 0x1c00_0000 | AMBER);
            c.stroke_round_argb(panel, RADIUS, 1.0, 0x9000_0000 | AMBER);
            c.circle_argb(x + 8, 414, 7, 0x3000_0000 | AMBER);
            c.circle_argb(x + 8, 414, 3, 0xff00_0000 | AMBER);
            c.text("NOT STARTED", [x + 22, 404, w - 30, 20], 11, 700, AMBER, LINE);
            c.text(&r.text, [x + 8, 428, w - 16, 70], 12, 400, INK, DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS);
            if let Some(n) = WIDGETS.iter().position(|w| w.what == What::StartAnyway)
                && usable(What::StartAnyway, s)
            {
                let b = &WIDGETS[n];
                let hot = s.hot == Some(n);
                draw_button(c, b.at, b.label, true, hot.then_some(hot_k), true);
                focus_ring(c, s, n);
            }
        }
        None => {
            // The app's mark, softly lit.
            let cx = x + w / 2;
            c.radial_glow(cx, 432, 150, 70, 0x38ff5c7c);
            c.tile(cx - 30, 404, 60);
            c.text("Vicity", [x, 470, w, 26], 18, 700, INK, LINE | DT_CENTER);
            c.text(
                concat!("Xbox Series compatibility layer  \u{00b7}  v", env!("CARGO_PKG_VERSION")),
                [x, 496, w, 20],
                11,
                400,
                FAINT,
                LINE | DT_CENTER,
            );
        }
    }
}

fn draw_inspector(c: &Canvas, s: &State, active_idx: Option<usize>) {
    let x = RIGHT_X;
    let w = WIDTH - x - 42;
    let y = TOP_H + 22;

    let Some(wgt) = active_idx.and_then(|i| WIDGETS.get(i)) else {
        return;
    };

    // The setting's name with a short accent rule, then what it does.
    let title = if wgt.label.is_empty() { "Game executable" } else { wgt.label };
    c.text(title, [x, y, w, 28], 18, 700, INK, LINE);
    c.gradient_h_argb([x, y + 34, 32, 3], 1, 0xff00_0000 | ACCENT, 0xff00_0000 | ORANGE);
    c.text(wgt.help, [x, y + 48, w, 118], 13, 400, SUBTEXT, DT_WORDBREAK);

    let mut meta: Vec<(&str, String, u32)> = Vec::new();
    match wgt.what {
        What::Fsr | What::FsrVersion | What::Framegen => {
            if s.choices.series_s {
                meta.push(("REQUIRES", "Xbox Series X mode".into(), AMBER));
            } else {
                meta.push(("IN-GAME", "Also in the F1 menu".into(), ACCENT_SOFT));
            }
        }
        What::Cap => {
            meta.push(("IN-GAME", "Also in the F1 menu".into(), ACCENT_SOFT));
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
                meta.push(("SWAP CHAIN", OUTPUTS.get(s.choices.output).map_or(OUTPUTS[0].0, |(k, _)| *k).into(), GOOD));
            }
        }
        What::RayTracing => {
            let (sets, col) = match s.choices.rt {
                2 => ("VICTORY_HW_RT + 5 companions", GOOD),
                1 => ("VICTORY_BVH_BUILDER=1", GOOD),
                _ => ("Nothing", DIM),
            };
            meta.push(("SETS", sets.into(), col));
            if s.choices.rt == 2 {
                let budget = if s.choices.blas_mb.trim().is_empty() { "The runtime's own".to_owned() } else { format!("{} MB", s.choices.blas_mb.trim()) };
                meta.push(("GEOMETRY BUDGET", budget, SUBTEXT));
            }
        }
        What::Stats => {
            let (sets, col) = match s.choices.stats {
                3 => ("VICTORY_PANEL=1", GOOD),
                2 => ("VICTORY_HUD=detail", GOOD),
                1 => ("VICTORY_FPS_COUNTER=1", GOOD),
                _ => ("Nothing", DIM),
            };
            meta.push(("SETS", sets.into(), col));
            meta.push(("IN GAME", "F3: off, counter, detail, panel".into(), SUBTEXT));
        }
        What::SkipIntro => {
            meta.push(("SCOPE", "Startup intro only (4K)".into(), GOOD));
            meta.push(("CUTSCENES", "Preserved".into(), SUBTEXT));
        }
        What::Record => {
            let dir = if s.choices.rec_dir.trim().is_empty() { "%LOCALAPPDATA%\\revictory\\rec".to_owned() } else { s.choices.rec_dir.trim().to_owned() };
            meta.push(("FOLDER", dir, SUBTEXT));
        }
        What::Prepare | What::Field(EXE) | What::Browse | What::Shaders | What::Warm | What::WarmAll | What::ToolsLogs | What::OpenRec | What::OpenPresets => {
            let found = Path::new(&s.choices.exe).is_file();
            meta.push(("GAME BINARY", if found { "Located".into() } else { "Not selected".into() }, if found { GOOD } else { AMBER }));
            if let Some(b) = s.build() {
                meta.push(("RUNTIME BUILD", file_name(&b.path), if b.path.is_file() { SUBTEXT } else { AMBER }));
            }
            match s.cache {
                CacheHealth::Checking => {
                    meta.push(("SHADERS", "Checking...".into(), SUBTEXT));
                }
                CacheHealth::Unknown => {
                    meta.push(("SHADERS", "Not known for this build".into(), DIM));
                }
                CacheHealth::Cold => {
                    meta.push(("SHADERS", "Not translated".into(), AMBER));
                    meta.push(("USED PIPELINES", "None recorded".into(), DIM));
                }
                CacheHealth::NeedsWork(c) | CacheHealth::Warm(c) => {
                    let (sh_lbl, sh_col) = if c.shaders_fresh {
                        (format!("Up to date ({})", fmt_num(c.shaders_count)), GOOD)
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
                        (format!("{} / {} warm", fmt_num(c.used_total), fmt_num(c.used_total)), GOOD)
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
        meta.push(("STATE", if on { "On".into() } else { "Off".into() }, if on { ACCENT_SOFT } else { DIM }));
    }

    if !meta.is_empty() {
        let my = y + 174;
        card(c, [x - 8, my, w + 16, 8 + 28 * meta.len() as i32]);
        let mut ry = my + 4;
        for (i, (k, v, col)) in meta.into_iter().enumerate() {
            if i > 0 {
                c.line_argb(x + 2, ry, x + w - 2, ry, 1.0, HAIRLINE_SOFT_ARGB);
            }
            c.text(k, [x + 4, ry, 130, 28], 11, 700, DIM, LINE);
            c.text(&v, [x + 134, ry, w - 138, 28], 12, 600, col, LINE | DT_RIGHT);
            ry += 28;
        }
    }

    let footer_hint = match s.tab {
        Tab::Picture | Tab::Tools => "Click a row to toggle or step; right-click a stepper to step back. Tab and Space work too.  \u{00b7}  Enter starts.",
        Tab::Play | Tab::Controls | Tab::PlayStation | Tab::Advanced => "",
    };
    c.text(footer_hint, [x, BOTTOM_Y - 52, w, 34], 11, 400, FAINT, DT_WORDBREAK);
}

/// Where a field's frame is: right of its label, or the whole widget when
/// it has none.
fn field_frame(w: &Widget) -> [i32; 4] {
    let [x, y, wide, h] = w.at;
    if w.label.is_empty() { w.at } else { [x + 176, y + 2, wide - 176, h - 4] }
}

/// Where the native control of field `id` goes (logical pixels).
fn edit_rect(id: i32) -> [i32; 4] {
    let Some(w) = WIDGETS.iter().find(|w| w.what == What::Field(id)) else { return [0, 0, 0, 0] };
    let [x, y, wide, h] = field_frame(w);
    match id {
        EXTRA => [x + 10, y + 8, wide - 20, h - 16],
        // (A combo box is as tall as its list when open.)
        VICTORY => [x, y, wide, 340],
        _ => [x + 12, y + (h - 18) / 2, wide - 24, 18],
    }
}

/// What a field holds, as the window shows it.
fn field_text(id: i32, s: &State) -> String {
    let c = &s.choices;
    match id {
        EXE => c.exe.clone(),
        EXTRA => one_line(&c.extra).replace("; ", "\r\n"),
        // A build the list has by its line, one typed in as it was typed.
        VICTORY => match s.build() {
            Some(b) if s.builds.contains(&b) => b.label(),
            _ => c.victory.clone(),
        },
        BLAS => c.blas_mb.clone(),
        ADAPTER => c.adapter.clone(),
        COORD => c.coordination_dir.clone(),
        REC_DIR => c.rec_dir.clone(),
        _ => String::new(),
    }
}

/// The grey text of an empty field.
fn cue(id: i32) -> &'static str {
    match id {
        EXE => "game_scarlett_master.exe",
        EXTRA => "VICTORY_NAME=value (one a line)",
        BLAS => "empty: the runtime's own",
        ADAPTER => "empty: the layer's pick (e.g. RX 9070)",
        COORD => "empty: none (e.g. D:\\victory-runs)",
        REC_DIR => "empty: %LOCALAPPDATA%\\revictory\\rec",
        PRESET_NAME => "e.g. walk-hw-60",
        _ => "",
    }
}

/// A field: its label, its frame, and what it holds (the native control
/// draws over it in the window; drawings of the window without it show it).
fn draw_field(c: &Canvas, s: &State, n: usize) {
    let w = &WIDGETS[n];
    let What::Field(id) = w.what else { return };
    let [x, y, _, h] = w.at;
    let hot = s.hot == Some(n);
    if !w.label.is_empty() {
        c.text(w.label, [x + 12, y, 164, h], 13, 600, if hot { 0xffffff } else { INK }, LINE);
    }
    let frame = field_frame(w);
    // (Opaque: the native control paints its own ground in this colour.)
    c.round_argb(frame, 8, 0xff00_0000 | FIELD_RGB);
    c.stroke_round_argb(frame, 8, 1.0, if hot { 0x50ffffff } else { 0x22ffffff });
    let [ex, ey, ew, eh] = edit_rect(id);
    let text = field_text(id, s);
    let (shown, col) = if text.is_empty() { (cue(id).to_owned(), FAINT) } else { (text, INK) };
    if id == EXTRA {
        c.text(&shown, [ex + 2, ey, ew, eh], 13, 400, col, DT_WORDBREAK | DT_EDITCONTROL);
    } else if id == VICTORY {
        c.text(&shown, [frame[0] + 10, frame[1], frame[2] - 42, frame[3]], 13, 400, col, LINE);
        let (ax, ay) = ((frame[0] + frame[2] - 18) as f32, (frame[1] + frame[3] / 2) as f32);
        c.polyline(&[(ax - 4.0, ay - 2.0), (ax, ay + 2.0), (ax + 4.0, ay - 2.0)], 1.5, 0xff00_0000 | SUBTEXT);
    } else {
        c.text(&shown, [ex + 2, ey - 4, ew, eh + 8], if id == EXE { 14 } else { 13 }, 400, col, LINE);
    }
    focus_ring(c, s, n);
}

/// Whether a widget sits on a card with the rows round it: a stepper, a
/// switch, or a field with its label across a whole column.
fn carded(w: &Widget) -> bool {
    matches!(w.kind, Kind::Step | Kind::Switch) || (w.kind == Kind::Field && !w.label.is_empty() && w.at[2] >= 500)
}

/// Whether the next widget is the next row of the same card.
fn row_follows(n: usize) -> bool {
    let (a, Some(b)) = (&WIDGETS[n], WIDGETS.get(n + 1)) else { return false };
    carded(b) && b.scope == a.scope && b.at[0] == a.at[0] && b.at[2] == a.at[2] && b.at[1] == a.at[1] + 40
}

/// The cards of a settings tab: one under each run of rows 40 apart.
fn cards(tab: Tab) -> Vec<[i32; 4]> {
    let mut out: Vec<[i32; 4]> = Vec::new();
    let mut open = false;
    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(tab) || !carded(w) {
            continue;
        }
        let [x, y, wide, h] = w.at;
        match out.last_mut() {
            Some(card) if open => card[3] = y + h + 4 - card[1],
            _ => out.push([x - 8, y - 4, wide + 16, h + 8]),
        }
        open = row_follows(n);
    }
    out
}

fn draw_settings_stage(c: &Canvas, s: &State) {
    // Section headings per tab.
    match s.tab {
        Tab::Picture => {
            heading(c, "UPSCALING & FRAME GENERATION", 42, 70, 640);
            heading(c, "FRAME RATE, RAY TRACING & DISPLAY", 42, 310, 640);
        }
        Tab::Tools => {
            heading(c, "GAME EXECUTABLE", 42, 70, 640);
            heading(c, "BEFORE AND DURING PLAY", 42, 150, 640);
            heading(c, "SHADERS & PIPELINE CACHE", 42, 422, 260);
            let (summary, scol) = cache_summary(s.cache);
            c.text(&summary, [306, 422, 376, 22], 12, 600, scol, LINE | DT_RIGHT);
            heading(c, "FOLDERS", 42, 492, 640);
        }
        Tab::Advanced => {
            heading(c, "RENDERER & STREAMING", 42, 70, 520);
            heading(c, "EXTRA SETTINGS", 42, 432, 260);
            c.text("one NAME=value a line, over all others", [262, 432, 300, 22], 11, 400, FAINT, LINE | DT_RIGHT);
            heading(c, "RUNTIME BUILD", 590, 70, 520);
            let runs = s.build().map_or_else(String::new, |b| {
                let missing = if b.path.is_file() { "" } else { "  (not found)" };
                format!("Runs {}{missing}", b.path.display())
            });
            c.text(&runs, [598, 142, 512, 20], 11, 400, if runs.ends_with("(not found)") { AMBER } else { FAINT }, LINE | DT_PATH_ELLIPSIS);
            heading(c, "HARDWARE RAY TRACING & DISPLAY", 590, 174, 520);
            heading(c, "TEST SETUP", 590, 334, 520);
            heading(c, "SAVE AS PRESET", 590, 454, 520);
        }
        Tab::Play | Tab::Controls | Tab::PlayStation => return,
    }
    for at in cards(s.tab) {
        card(c, at);
    }

    // The row lit: the one hovered, else the one chosen last.
    let active_idx = s
        .hot
        .filter(|&i| WIDGETS[i].scope == Scope::Tab(s.tab))
        .or_else(|| s.selected.filter(|&i| WIDGETS[i].scope == Scope::Tab(s.tab)))
        .or_else(|| first_inspectable(s.tab));
    let hot_k = ease_out(s.hot_k());

    let mut choices = s.choices.clone();
    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(s.tab) {
            continue;
        }
        let on = usable(w.what, s);
        let highlighted = active_idx == Some(n) && (s.tab != Tab::Advanced || s.hot == Some(n) || s.keyboard);
        let hot = on && s.hot == Some(n);
        let [x, y, wide, h] = w.at;

        if carded(w) && row_follows(n) {
            c.line_argb(x + 8, y + h + 2, x + wide - 8, y + h + 2, 1.0, HAIRLINE_SOFT_ARGB);
        }
        if highlighted && matches!(w.kind, Kind::Step | Kind::Switch) {
            let k = if s.hot == Some(n) { hot_k } else { 1.0 };
            c.round_argb([x - 4, y, wide + 8, h], 8, fade(0x14ffffff, k));
            c.round_argb([x - 4, y + 9, 3, h - 18], 1, fade(0xff00_0000 | ACCENT, k));
        }
        let text_col = if !on { FAINT } else { INK };

        match w.kind {
            Kind::Step => {
                c.text(w.label, [x + 12, y, 210, h], 14, if highlighted { 600 } else { 400 }, text_col, LINE);
                let (all, at) = values(w.what, &s.choices);
                let value = all.get(at).map_or("", String::as_str);
                c.text(value, [x + 216, y, wide - 334, h], 13, 600, text_col, LINE | DT_RIGHT);
                draw_steps(c, at, all.len().max(1), x + wide - 64, y + h / 2, highlighted);
                let arrow = if !on { FAINT } else if highlighted { INK } else { SUBTEXT };
                draw_arrows(c, w.at, 0xff00_0000 | arrow, false);
            }
            Kind::Switch => {
                let set = switch_of(w.what, &mut choices).is_some_and(|b| *b);
                c.text(w.label, [x + 12, y, wide - 80, h], 14, if highlighted { 600 } else { 400 }, text_col, LINE);
                draw_toggle(c, [x + wide - 50, y + (h - 20) / 2, 38, 20], set, on, s.flip_k(w.what));
            }
            Kind::Button => {
                let warn = on
                    && ((w.what == What::Shaders && s.cache.needs_shaders()) || (w.what == What::Warm && s.cache.needs_warm()));
                draw_button(c, w.at, w.label, on, hot.then_some(hot_k), warn);
                focus_ring(c, s, n);
            }
            Kind::Field => draw_field(c, s, n),
            _ => {}
        }
    }

    if s.tab != Tab::Advanced {
        draw_inspector(c, s, active_idx);
    }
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

/// The colour of something lit on the drawn pads.
const LIT: u32 = 0xff00_0000 | ACCENT;

/// An original outline of a pad (no artwork of anyone's): body and grips,
/// bumpers and triggers, sticks, D-pad, four face buttons, View and Menu;
/// leader lines from the rows, the row in use (`lit`) in the accent.
fn draw_pad(c: &Canvas, lit: Option<usize>) {
    let (cx, cy) = PAD_CENTER;
    let at = |(dx, dy): (i32, i32)| (cx + dx, cy + dy);
    let part = lit.and_then(|r| CONTROL_ROWS.get(r)).map(|row| row.part);
    let glow = |p: Part| part == Some(p);
    // Triggers, then bumpers, behind the body.
    for (side, trigger_part, bumper_part) in [(-1, Part::LeftTrigger, Part::LeftBumper), (1, Part::RightTrigger, Part::RightBumper)] {
        let trigger = [cx + side * 136 - 32, cy - 150, 64, 34];
        c.round_argb(trigger, 12, if glow(trigger_part) { 0xff3d1f2c } else { 0xff24212c });
        let (width, edge) = if glow(trigger_part) { (2.0, LIT) } else { (1.0, 0x50ffffff) };
        c.stroke_round_argb(trigger, 12, width, edge);
        let bumper = [cx + side * 132 - 46, cy - 120, 92, 24];
        c.round_argb(bumper, 10, if glow(bumper_part) { 0xff45222f } else { 0xff2c2936 });
        let (width, edge) = if glow(bumper_part) { (2.0, LIT) } else { (1.0, 0x60ffffff) };
        c.stroke_round_argb(bumper, 10, width, edge);
    }
    const BODY: [(i32, i32); 26] = [
        (0, -90), (70, -94), (118, -100), (152, -88), (172, -60), (184, -16), (192, 40), (196, 92), (184, 124),
        (156, 130), (132, 108), (108, 74), (76, 58), (0, 58), (-76, 58), (-108, 74), (-132, 108), (-156, 130),
        (-184, 124), (-196, 92), (-192, 40), (-184, -16), (-172, -60), (-152, -88), (-118, -100), (-70, -94),
    ];
    let body = BODY.map(|(dx, dy)| ((cx + dx) as f32, (cy + dy) as f32));
    c.curve_argb(&body, 0xf62e2b38, 0xf617151d, 0x70ffffff);
    // A faint inner rim.
    let inner = BODY.map(|(dx, dy)| ((cx as f32) + dx as f32 * 0.93, (cy as f32) + dy as f32 * 0.9 - 2.0));
    c.curve_argb(&inner, 0x10ffffff, 0x00ffffff, 0x14ffffff);

    // Leader lines, under the parts they end at; the lit one last, on top,
    // with a dot where it ends.
    let mut order: Vec<usize> = (0..CONTROL_ROWS.len()).filter(|&r| Some(r) != lit).collect();
    order.extend(lit.filter(|&r| r < CONTROL_ROWS.len()));
    for r in order {
        let mut from = row_edge(r);
        let (width, argb) = if lit == Some(r) { (1.6, LIT) } else { (1.0, 0x3cffffff) };
        for (i, &point) in CONTROL_ROWS[r].route.iter().enumerate() {
            // The first point is level with the row.
            let to = if i == 0 { (cx + point.0, from.1) } else { at(point) };
            c.line_argb(from.0, from.1, to.0, to.1, width, argb);
            from = to;
        }
        let dot = if lit == Some(r) { LIT } else { 0x80ffffff };
        c.circle_argb(from.0, from.1, 2, dot);
    }

    // Sticks.
    for ((dx, dy), p) in [((-108, -38), Part::LeftStick), ((58, 18), Part::RightStick)] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 25, 0xff111016);
        let (width, edge) = if glow(p) { (2.0, LIT) } else { (1.0, 0x5cffffff) };
        c.ring_argb(x, y, 25, width, edge);
        c.circle_argb(x, y, 16, if glow(p) { 0xff4a2534 } else { 0xff2f2c39 });
        c.ring_argb(x, y, 16, 1.0, 0x44ffffff);
        c.ring_argb(x, y, 10, 1.0, 0x1effffff);
    }
    // D-pad: the arm in use lit.
    let (x, y) = at((-58, 18));
    c.circle_argb(x, y, 27, 0x50000000);
    c.round_argb([x - 24, y - 8, 48, 16], 3, 0xff383542);
    c.round_argb([x - 8, y - 24, 16, 48], 3, 0xff383542);
    let (xf, yf) = (x as f32, y as f32);
    for ((dx, dy), p) in [((0, -1), Part::PadUp), ((0, 1), Part::PadDown), ((-1, 0), Part::PadLeft), ((1, 0), Part::PadRight)] {
        if glow(p) {
            c.round_argb([x + dx * 16 - 8, y + dy * 16 - 8, 16, 16], 3, LIT);
        }
        let (dx, dy) = (dx as f32, dy as f32);
        let (tx, ty) = (xf + dx * 17.0, yf + dy * 17.0);
        let (px_, py_) = (dy, -dx);
        let tip = (tx + dx * 4.0, ty + dy * 4.0);
        let arrow = if glow(p) { 0xffffffff } else { 0x9cffffff };
        c.triangle_argb([tip, (tx + px_ * 4.0, ty + py_ * 4.0), (tx - px_ * 4.0, ty - py_ * 4.0)], arrow);
    }
    // Face buttons, each in a colour of ours.
    for (label, (dx, dy), rgb, p) in [
        ("Y", (108, -54), AMBER, Part::FaceY),
        ("X", (84, -30), 0x7fa8ff, Part::FaceX),
        ("B", (132, -30), ACCENT, Part::FaceB),
        ("A", (108, -6), GOOD, Part::FaceA),
    ] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 11, 0xff17151d);
        c.circle_argb(x, y, 11, if glow(p) { 0x7000_0000 | rgb } else { 0x2600_0000 | rgb });
        c.ring_argb(x, y, 11, 1.4, 0xc800_0000 | rgb);
        if glow(p) {
            c.ring_argb(x, y, 15, 2.0, LIT);
        }
        c.text(label, [x - 11, y - 11, 22, 22], 11, 700, if glow(p) { INK } else { rgb }, LINE | DT_CENTER);
    }
    // View and Menu, and the middle button with our monogram.
    for (dx, p) in [(-28, Part::View), (28, Part::Menu)] {
        let (x, y) = at((dx, -56));
        let key = [x - 9, y - 6, 18, 12];
        c.round_argb(key, 5, if glow(p) { LIT } else { 0xff24212c });
        c.stroke_round_argb(key, 5, 1.0, if glow(p) { LIT } else { 0x60ffffff });
    }
    let (x, y) = at((0, -78));
    c.circle_argb(x, y, 13, 0xff15131b);
    c.ring_argb(x, y, 13, 1.4, 0xb000_0000 | ACCENT);
    c.monogram(x as f32 - 5.6, y as f32 - 4.0, 8.0, 0xff00_0000 | ACCENT_SOFT);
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

/// A row of the Controls or PS5 PAD tab: its ground, by how it is in use.
fn draw_bind_ground(c: &Canvas, at: [i32; 4], hover: Option<f32>, capturing: bool) {
    let (fill, border) = if capturing { (0x2600_0000 | ACCENT, 0xc000_0000 | ACCENT) } else { (0x0dffffff, 0x16ffffff) };
    c.round_argb(at, 8, fill);
    c.stroke_round_argb(at, 8, 1.0, border);
    if let Some(k) = hover.filter(|_| !capturing) {
        c.round_argb(at, 8, fade(0x10ffffff, k));
        c.stroke_round_argb(at, 8, 1.0, fade(0x38ffffff, k));
    }
}

/// The pad input's name in a small tinted chip at the left of a row.
fn draw_tag(c: &Canvas, at: [i32; 4], strong: bool) -> [i32; 4] {
    let [x, y, _, h] = at;
    let chip = [x + 6, y + 6, 58, h - 12];
    c.round_argb(chip, 6, if strong { 0x4400_0000 | ACCENT } else { 0x2200_0000 | ACCENT });
    chip
}

/// A setting row of the Controls or PS5 PAD tab, on its own small card.
fn draw_setting_ground(c: &Canvas, at: [i32; 4], hover: Option<f32>) {
    c.round_argb(at, RADIUS, CARD_ARGB);
    c.stroke_round_argb(at, RADIUS, 1.0, CARD_EDGE_ARGB);
    if let Some(k) = hover {
        c.round_argb(at, RADIUS, fade(0x10ffffff, k));
    }
}

fn draw_controls_stage(c: &Canvas, s: &State) {
    heading(c, "KEYBOARD & MOUSE", 30, 64, 400);
    c.text("The game's pad on the keyboard and mouse, beside any controller.", [430, 64, 692, 22], 11, 400, FAINT, LINE | DT_RIGHT);

    let capture_row = s.capture.map(|k| k.row);
    let hot_row = s.hot.and_then(|n| match WIDGETS[n].what {
        What::Bind(r) => Some(usize::from(r)),
        _ => None,
    });
    draw_pad(c, capture_row.or(hot_row));
    let hot_k = ease_out(s.hot_k());

    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(Tab::Controls) {
            continue;
        }
        let hot = s.hot == Some(n);
        let hover = hot.then_some(hot_k);
        let [x, y, wide, h] = w.at;
        match w.what {
            What::Bind(r) => {
                let r = usize::from(r);
                let row = &CONTROL_ROWS[r];
                let capturing = capture_row == Some(r);
                draw_bind_ground(c, w.at, hover, capturing);
                let chip = draw_tag(c, w.at, capturing || hot);
                c.text(row.tag, chip, 10, 700, ACCENT_SOFT, LINE | DT_CENTER);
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
                    c.text(&prompt, [label_end, y, right - label_end, h], 11, 700, ACCENT_SOFT, LINE | DT_RIGHT);
                    continue;
                }
                let names = row_keys(row, &s.controls);
                if names.is_empty() {
                    c.text("UNBOUND", [label_end, y, right - label_end, h], 11, 700, AMBER, LINE | DT_RIGHT);
                    continue;
                }
                draw_key_caps(c, &names, label_end, right, y, h, INK);
            }
            What::MouseSens => {
                draw_setting_ground(c, w.at, hover);
                c.text(w.label, [x + 14, y, 180, h], 13, 600, INK, LINE);
                let value = format!("{:.2}", s.controls.mouse_sens);
                c.text(&value, [x + wide - 124, y, 66, h], 13, 700, INK, LINE | DT_RIGHT);
                draw_arrows(c, w.at, 0xff00_0000 | if hot { INK } else { SUBTEXT }, false);
            }
            What::InvertY | What::MouseLook => {
                let set = if w.what == What::InvertY { s.controls.invert_y } else { s.controls.mouse_look };
                draw_setting_ground(c, w.at, hover);
                c.text(w.label, [x + 14, y, wide - 70, h], 13, 600, INK, LINE);
                draw_toggle(c, [x + wide - 50, y + (h - 20) / 2, 38, 20], set, true, s.flip_k(w.what));
            }
            What::ResetControls => draw_button(c, w.at, w.label, true, hover, false),
            _ => {}
        }
    }

    // What to do now, or what the last change did.
    let band = [30, 428, 1092, 32];
    if let Some(k) = &s.capture {
        c.round_argb(band, 8, 0x2400_0000 | ACCENT);
        c.stroke_round_argb(band, 8, 1.0, 0x8c00_0000 | ACCENT);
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
        c.circle_argb(48, 444, 3, 0xff00_0000 | GOOD);
        c.text(&s.controls_note, [58, 428, 1050, 32], 12, 600, GOOD, LINE);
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
    match symbol {
        Symbol::Triangle => {
            let top = (xf, yf - rf);
            let left = (xf - rf * 0.95, yf + rf * 0.7);
            let right = (xf + rf * 0.95, yf + rf * 0.7);
            c.polyline(&[top, left, right, top], width, argb);
        }
        Symbol::Circle => c.ring_argb(x, y, r, width, argb),
        Symbol::Cross => {
            let d = rf * 0.85;
            c.polyline(&[(xf - d, yf - d), (xf + d, yf + d)], width, argb);
            c.polyline(&[(xf - d, yf + d), (xf + d, yf - d)], width, argb);
        }
        Symbol::Square => {
            let d = rf * 0.8;
            c.polyline(&[(xf - d, yf - d), (xf + d, yf - d), (xf + d, yf + d), (xf - d, yf + d), (xf - d, yf - d)], width, argb);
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
/// rows, the row in use (`lit`) in the accent.
fn draw_dualsense(c: &Canvas, lit: Option<usize>, light: u32) {
    let (cx, cy) = PAD_CENTER;
    let at = |(dx, dy): (i32, i32)| (cx + dx, cy + dy);
    let part = lit.and_then(|r| PS_ROWS.get(r)).map(|row| row.part);
    let glow = |p: Part| part == Some(p);
    const KEY: u32 = 0xff2b2834;
    const KEY_EDGE: u32 = 0x60000000;
    // L2/R2, then L1/R1, behind the shell.
    for (side, trigger_part, bumper_part) in [(-1, Part::LeftTrigger, Part::LeftBumper), (1, Part::RightTrigger, Part::RightBumper)] {
        let trigger = [if side < 0 { cx - 166 } else { cx + 100 }, cy - 152, 66, 34];
        c.round_argb(trigger, 12, if glow(trigger_part) { 0xff3d1f2c } else { 0xff2d2a36 });
        let (width, edge) = if glow(trigger_part) { (2.0, LIT) } else { (1.0, 0x66ffffff) };
        c.stroke_round_argb(trigger, 12, width, edge);
        let bumper = [if side < 0 { cx - 172 } else { cx + 80 }, cy - 118, 92, 20];
        c.round_argb(bumper, 8, if glow(bumper_part) { 0xff45222f } else { 0xff3a3644 });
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
    c.curve_argb(&shell, 0xffeeebf3, 0xffc5c0d0, 0xd0ffffff);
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
        let (width, argb) = if lit == Some(r) { (1.6, LIT) } else { (1.0, 0xb08e88a0) };
        for (i, &point) in PS_ROWS[r].route.iter().enumerate() {
            let to = if i == 0 { (cx + point.0, from.1) } else { at(point) };
            c.line_argb(from.0, from.1, to.0, to.1, width, argb);
            from = to;
        }
        c.circle_argb(from.0, from.1, 2, if lit == Some(r) { LIT } else { 0xff8e88a0 });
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
        (Symbol::Triangle, (130, -62), GOOD, Part::FaceY),
        (Symbol::Circle, (152, -40), ACCENT, Part::FaceB),
        (Symbol::Cross, (130, -18), 0x7fa8ff, Part::FaceA),
        (Symbol::Square, (108, -40), 0xe58ae0, Part::FaceX),
    ] {
        let (x, y) = at((dx, dy));
        c.circle_argb(x, y, 11, if glow(p) { 0xff3d1f2c } else { KEY });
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
        c.circle_argb(x, y, 14, if glow(p) { 0xff4a2534 } else { 0xff2b2834 });
        c.ring_argb(x, y, 14, 1.0, 0x50ffffff);
        c.ring_argb(x, y, 9, 1.0, 0x24ffffff);
    }
    // The PS button (our monogram, not its logo) and the mute button.
    let (x, y) = at((0, 26));
    c.circle_argb(x, y, 10, 0xff1a1722);
    c.ring_argb(x, y, 10, 1.0, 0x60ffffff);
    c.monogram(x as f32 - 4.9, y as f32 - 3.5, 7.0, 0xff00_0000 | ACCENT_SOFT);
    c.round_argb([x - 7, y + 18, 14, 5], 2, 0xff3a3644);
}

/// Key caps from `right` leftward, as many as fit after `left`.
fn draw_key_caps(c: &Canvas, names: &[String], left: i32, right: i32, y: i32, h: i32, ink: u32) {
    let mut cx = right;
    for name in names.iter().rev() {
        let cw = (c.text_width(name, 11, 700) + 14).max(24);
        if cx - cw < left {
            break;
        }
        cx -= cw;
        let cap = [cx, y + 5, cw, h - 10];
        let mouse = name.ends_with("MB") || name.starts_with("MB");
        c.round_argb(cap, 6, if mouse { 0x2600_0000 | ACCENT } else { 0x1cffffff });
        c.stroke_round_argb(cap, 6, 1.0, if mouse { 0x8000_0000 | ACCENT } else { 0x34ffffff });
        c.line_argb(cap[0] + 4, cap[1] + cap[3] - 1, cap[0] + cap[2] - 4, cap[1] + cap[3] - 1, 1.0, 0x24ffffff);
        c.text(name, cap, 11, 700, ink, LINE | DT_CENTER);
        cx -= 5;
    }
}

fn draw_playstation_stage(c: &Canvas, s: &State) {
    heading(c, "PLAYSTATION PAD", 30, 64, 400);
    c.text(
        "DualSense, DualSense Edge or DualShock 4, USB or Bluetooth: no Steam Input needed  \u{00b7}  keys: the keyboard's for the same",
        [380, 64, 742, 22],
        11,
        400,
        FAINT,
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
    let hot_k = ease_out(s.hot_k());

    for (n, w) in WIDGETS.iter().enumerate() {
        if w.scope != Scope::Tab(Tab::PlayStation) {
            continue;
        }
        let hot = s.hot == Some(n);
        let hover = hot.then_some(hot_k);
        let [x, y, wide, h] = w.at;
        match w.what {
            What::PsRow(r) => {
                let row = &PS_ROWS[usize::from(r)];
                let control = &CONTROL_ROWS[row.control];
                draw_bind_ground(c, w.at, hover, false);
                let chip = draw_tag(c, w.at, hot);
                match row.symbol {
                    Some(symbol) => draw_symbol(c, symbol, chip[0] + chip[2] / 2, chip[1] + chip[3] / 2, 6, 1.6, 0xff00_0000 | ACCENT_SOFT),
                    None => c.text(row.tag, chip, 10, 700, ACCENT_SOFT, LINE | DT_CENTER),
                }
                c.text(control.action, [x + 72, y, 130, h], 13, 600, INK, LINE);
                let label_end = x + 72 + c.text_width(control.action, 13, 600) + 10;
                let names = row_keys(control, &s.controls);
                if names.is_empty() {
                    c.text("NO KEY", [label_end, y, x + wide - 6 - label_end, h], 11, 700, FAINT, LINE | DT_RIGHT);
                } else {
                    draw_key_caps(c, &names, label_end, x + wide - 6, y, h, SUBTEXT);
                }
                focus_ring(c, s, n);
            }
            What::Pad => {
                draw_setting_ground(c, w.at, hover);
                c.text(w.label, [x + 14, y, 180, h], 13, 600, INK, LINE);
                let (all, at) = values(What::Pad, &s.choices);
                let value = all.get(at).map_or("", String::as_str);
                c.text(value, [x + wide - 230, y, 166, h], 13, 700, if s.choices.pad == 0 { DIM } else { INK }, LINE | DT_RIGHT);
                draw_arrows(c, w.at, 0xff00_0000 | if hot { INK } else { SUBTEXT }, false);
                focus_ring(c, s, n);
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
        let cw = c.text_width(name, 10, 700) + 22;
        let chip = [ex, 479, cw, 22];
        c.round_argb(chip, 11, if on { 0x2200_0000 | GOOD } else { 0x0cffffff });
        c.text(name, chip, 10, 700, if on { GOOD } else { FAINT }, LINE | DT_CENTER);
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

    // Left: what state the launcher is in, a few chips, and one line of
    // detail (hover help, the job, the last message, or what will run).
    let exe_ok = Path::new(&s.choices.exe).is_file();
    let busy = BUSY.load(Ordering::Acquire);
    let is_error = s.status.starts_with("Ended with") || s.status.starts_with("Not started");
    let (dot_col, state_label, state_col) = if busy {
        (ACCENT, "Working", ACCENT_SOFT)
    } else if !exe_ok {
        (AMBER, "Game missing", AMBER)
    } else if is_error {
        (AMBER, "Not started", AMBER)
    } else {
        (GOOD, "Ready to play", INK)
    };
    let hot_k = ease_out(s.hot_k());

    if let Some((n, area)) = WIDGETS.iter().enumerate().find(|(_, w)| w.what == What::StatusArea) {
        if let Some(p) = &s.progress {
            let x = area.at[0] + 6;
            let w = area.at[2] - 16;
            let row1_y = area.at[1] + 2;
            c.circle_argb(x + 4, row1_y + 10, 7, 0x3000_0000 | ACCENT);
            c.circle_argb(x + 4, row1_y + 10, 3, 0xff00_0000 | ACCENT);
            let heading = if p.steps > 1 { format!("Step {} of {}  \u{00b7}  {}", p.step, p.steps, p.title) } else { p.title.clone() };
            c.text(&heading, [x + 16, row1_y, w - 116, 20], 13, 700, INK, LINE);
            let done = p.total > 0 && p.done >= p.total;
            let pct_text = if p.total > 0 { format!("{}%", (p.done.min(p.total) * 100) / p.total) } else { "Working".to_owned() };
            c.text(&pct_text, [x + w - 96, row1_y, 96, 20], 13, 700, if done { GOOD } else { ACCENT_SOFT }, LINE | DT_RIGHT);

            let bar = [x, area.at[1] + 28, w, 8];
            c.round_argb(bar, 4, 0x1cffffff);
            let fill_w = if p.total > 0 {
                let ratio = p.done.min(p.total) as f64 / p.total as f64;
                ((w as f64) * ratio).round() as i32
            } else {
                (w / 4).max(40)
            };
            if fill_w > 0 {
                let fill = [bar[0], bar[1], fill_w.clamp(8, w), bar[3]];
                if done {
                    c.round_argb(fill, 4, 0xff00_0000 | GOOD);
                } else {
                    c.round_argb([fill[0], fill[1] - 3, fill[2], fill[3] + 6], 7, 0x1800_0000 | ORANGE);
                    c.gradient_h_argb(fill, 4, 0xff00_0000 | ACCENT, 0xff00_0000 | ORANGE);
                }
            }
            c.text(&p.detail, [x, area.at[1] + 42, w, 20], 12, 400, SUBTEXT, LINE);
        } else {
            let hot = s.hot == Some(n);
            if hot {
                c.round_argb(area.at, RADIUS, fade(0x0effffff, hot_k));
            }
            let row1_y = area.at[1] + 5;
            c.circle_argb(area.at[0] + 12, row1_y + 11, 7, 0x2c00_0000 | dot_col);
            c.circle_argb(area.at[0] + 12, row1_y + 11, 3, 0xff00_0000 | dot_col);
            c.text(state_label, [area.at[0] + 26, row1_y, 122, 22], 14, 700, state_col, LINE);

            // Status chips along the first line.
            let mut cx = area.at[0] + 26 + c.text_width(state_label, 14, 700) + 16;
            let cache_badge = match s.cache {
                CacheHealth::Checking => ("Checking", SUBTEXT),
                CacheHealth::Unknown => ("Cache ?", DIM),
                CacheHealth::Cold => ("Cache cold", AMBER),
                CacheHealth::NeedsWork(_) => ("Rebuild cache", AMBER),
                CacheHealth::Warm(_) => ("Cache warm", GOOD),
            };
            let display_badge = match (&s.display, s.choices.display_check) {
                (_, false) => ("Display unchecked", AMBER),
                (Some(d), true) if d.fine() => ("Display OK", GOOD),
                (Some(_), true) => ("Display refuses", AMBER),
                (None, true) => ("Display ?", SUBTEXT),
            };
            let badges: [(&str, u32); 4] = [
                cache_badge,
                display_badge,
                if s.choices.safe() { ("Safe mode", AMBER) } else { ("Fast mode", GOOD) },
                if s.choices.prepare != 0 {
                    ("Prepares", ACCENT_SOFT)
                } else if s.choices.log {
                    ("Logs on", SUBTEXT)
                } else {
                    ("Logs off", FAINT)
                },
            ];
            for (label, col) in badges {
                let bw = c.text_width(label, 11, 600) + 20;
                let chip = [cx, row1_y + 1, bw, 20];
                c.round_argb(chip, 10, 0x1a00_0000 | col);
                c.text(label, chip, 11, 600, col, LINE | DT_CENTER);
                cx += bw + 6;
            }

            let has_live_msg = !s.status.is_empty() && s.status != "Ready." && !s.status.starts_with("Choose the game");
            let hovered_help = s
                .hot
                .map(|idx| &WIDGETS[idx])
                .filter(|w| {
                    w.what != What::StatusArea
                        && (w.scope == Scope::Global || matches!(s.tab, Tab::Play | Tab::Controls | Tab::PlayStation | Tab::Advanced))
                })
                .map(|w| w.help);

            let (detail, detail_col): (String, u32) = if let Some(help) = hovered_help {
                (help.to_owned(), DIM)
            } else if busy {
                (s.status.clone(), ACCENT_SOFT)
            } else if is_error {
                (s.status.clone(), AMBER)
            } else if has_live_msg {
                (s.status.clone(), GOOD)
            } else if !exe_ok {
                (format!("Click here to locate {TITLE} and enable launch."), AMBER)
            } else {
                let what = match s.preset() {
                    Some(p) if s.changes().is_empty() => format!("Preset {}", p.name),
                    Some(p) => format!("Preset {} (changed)", p.name),
                    None => "My own settings".to_owned(),
                };
                let build = s.build().map_or_else(String::new, |b| format!("  \u{00b7}  runs {}", file_name(&b.path)));
                (format!("{what}{build}  \u{00b7}  Enter starts"), SUBTEXT)
            };
            c.text(&detail, [area.at[0] + 8, area.at[1] + 34, area.at[2] - 16, 22], 12, 400, detail_col, LINE);
        }
    }

    // Far right: Start (Cancel while something is prepared).
    if let Some((n, w)) = WIDGETS.iter().enumerate().find(|(_, w)| w.what == What::Play) {
        let has_progress = s.progress.is_some();
        let on = usable(w.what, s);
        let hot = on && s.hot == Some(n);
        let k = if hot { hot_k } else { 0.0 };
        if has_progress {
            c.round_argb(w.at, 12, 0x2600_0000 | DANGER);
            c.stroke_round_argb(w.at, 12, 1.0, 0xa000_0000 | DANGER);
            c.round_argb(w.at, 12, fade(0xff00_0000 | DANGER, k));
            c.text("Cancel", w.at, 17, 700, if hot { INK } else { 0xff8a8e }, LINE | DT_CENTER);
        } else if on {
            c.glow(w.at, 12, fade(0x5cff6a5a, 0.55 + 0.45 * k));
            c.gradient_h_argb(w.at, 12, 0xff00_0000 | ACCENT, 0xff00_0000 | ORANGE);
            c.gradient_h_argb(w.at, 12, fade(0xff00_0000 | ACCENT_HOT, k), fade(0xff00_0000 | ORANGE_HOT, k));
            c.stroke_round_argb(w.at, 12, 1.0, 0x40ffffff);
            let label_w = c.text_width("Start", 18, 700);
            let total = 14 + 10 + label_w;
            let left = w.at[0] + (w.at[2] - total) / 2;
            let ty = w.at[1] as f32 + w.at[3] as f32 * 0.5;
            let tx = left as f32;
            c.polygon_argb(&[(tx, ty - 7.5), (tx + 13.0, ty), (tx, ty + 7.5)], 0xff00_0000 | INK_DARK);
            c.text("Start", [left + 24, w.at[1], label_w + 4, w.at[3]], 18, 700, INK_DARK, LINE);
        } else {
            c.round_argb(w.at, 12, 0x12ffffff);
            c.stroke_round_argb(w.at, 12, 1.0, HAIRLINE_ARGB);
            c.text("Busy\u{2026}", w.at, 17, 700, FAINT, LINE | DT_CENTER);
        }
        focus_ring(c, s, n);
    }
}

/// The window's ground: the waterfront under a night scrim, a warm glow low
/// on the right and a cool one high on the left. Drawn once into a bitmap
/// the size of the window (see [`base_bitmap`]).
fn draw_backdrop(c: &Canvas, a: &Assets) {
    c.fill_rect_argb([0, 0, WIDTH, HEIGHT], 0xff00_0000 | NIGHT_RGB);
    if a.background != 0 {
        c.image(a.background, [0, 0, WIDTH, HEIGHT]);
    }
    // Dense on the left where the lists are, thinner on the right.
    c.gradient_h_argb([0, 0, WIDTH, HEIGHT], 0, 0xf20e0c13, 0xd40e0c13);
    c.gradient_v_argb([0, HEIGHT / 2, WIDTH, HEIGHT / 2], 0x000e0c13, 0xb00e0c13);
    c.radial_glow(1010, 690, 620, 300, 0x2cff5c7c);
    c.radial_glow(90, -60, 560, 260, 0x147a5cff);
}

/// The backdrop drawn at the window's size (redrawn when the DPI changes).
static BASE: Mutex<Option<(u32, usize)>> = Mutex::new(None);

fn base_bitmap(a: &Assets) -> usize {
    let dpi = DPI.load(Ordering::Relaxed);
    let mut base = BASE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, bitmap)) = *base
        && at == dpi
    {
        return bitmap;
    }
    // SAFETY: a bitmap and its graphics of ours; the bitmap is kept for the
    // process's life (the one of another DPI is disposed of).
    unsafe {
        if let Some((_, old)) = base.take() {
            GdipDisposeImage(old as *mut GpImage);
        }
        const PARGB32: i32 = 0x000E_200B;
        let mut bitmap = null_mut();
        if GdipCreateBitmapFromScan0(px(WIDTH), px(HEIGHT), 0, PARGB32, null(), &mut bitmap) != Ok || bitmap.is_null() {
            return 0;
        }
        let mut graphics = null_mut();
        if GdipGetImageGraphicsContext(bitmap.cast(), &mut graphics) != Ok {
            GdipDisposeImage(bitmap.cast());
            return 0;
        }
        GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
        GdipSetInterpolationMode(graphics, InterpolationModeHighQualityBicubic);
        draw_backdrop(&Canvas { graphics, dc: null_mut() }, a);
        GdipDeleteGraphics(graphics);
        *base = Some((dpi, bitmap as usize));
        bitmap as usize
    }
}

fn draw(c: &Canvas, s: &State) {
    let a = assets();
    match base_bitmap(a) {
        0 => draw_backdrop(c, a),
        base => c.image(base, [0, 0, WIDTH, HEIGHT]),
    }

    match s.tab {
        Tab::Play => draw_play(c, s),
        Tab::Picture | Tab::Tools | Tab::Advanced => draw_settings_stage(c, s),
        Tab::Controls => draw_controls_stage(c, s),
        Tab::PlayStation => draw_playstation_stage(c, s),
    }
    // After a tab change the page comes up out of the night.
    let k = s.tab_k();
    if k < 1.0 {
        c.fill_rect_argb([0, TOP_H, WIDTH, BOTTOM_Y - TOP_H], fade(0xff00_0000 | NIGHT_RGB, 0.9 * (1.0 - ease_out(k))));
    }

    draw_top_bar(c, s);
    draw_bottom_bar(c, s);

    // A crisp hairline round the frameless window.
    c.stroke_round_argb([0, 0, WIDTH - 1, HEIGHT - 1], 0, 1.0, 0x22ffffff);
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

/// The tab a field is on.
fn tab_of_field(id: i32) -> Tab {
    WIDGETS.iter().find(|w| w.what == What::Field(id)).and_then(|w| match w.scope {
        Scope::Tab(t) => Some(t),
        Scope::Global => None,
    }).unwrap_or(Tab::Advanced)
}

fn sync_edits(window: HWND, tab: Tab) {
    // SAFETY: child controls of our window; only shown on the tab that hosts them.
    unsafe {
        for id in FIELDS {
            let edit = GetDlgItem(window, id);
            if !edit.is_null() {
                ShowWindow(edit, if tab_of_field(id) == tab { SW_SHOW } else { SW_HIDE });
            }
        }
    }
}

fn switch_tab(window: HWND, tab: Tab) {
    let changed = with(|s| {
        if s.tab == tab {
            return false;
        }
        s.tab_from = Some(s.tab);
        s.tab_since = Some(Instant::now());
        s.tab = tab;
        s.hot = None;
        s.selected = first_inspectable(tab);
        true
    })
    .unwrap_or(false);
    if changed {
        // What was typed counts from now on (the cache's state and the
        // checks may depend on it).
        let before = with(|s| s.choices.clone());
        let now = chosen(window);
        if before.as_ref() != Some(&now) {
            refresh_cache(window);
        }
        if tab == Tab::Play {
            refresh_checks(window);
        }
        sync_edits(window, tab);
        // SAFETY: return focus to main window so Q/E/Enter/Esc keep working cleanly.
        unsafe { SetFocus(window) };
        again(window);
        animate(window);
    }
}

/// Frames for what moves, until it stops (see `ANIM_TIMER`).
fn animate(window: HWND) {
    // SAFETY: a timer of our window.
    unsafe { SetTimer(window, ANIM_TIMER, 15, None) };
}

fn text(window: HWND, id: i32) -> String {
    let mut buffer = vec![0u16; 8192];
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

/// Why the start did not happen (shown on the Play tab).
pub(super) fn refused(window: HWND, r: Refusal) {
    with(|s| s.refusal = Some(r));
    again(window);
}

/// How the run that just ended went.
pub(super) fn last_run(window: HWND, r: LastRun) {
    with(|s| s.last_run = Some(r));
    again(window);
}

fn refresh_cache(window: HWND) {
    with(|s| s.cache = CacheHealth::Checking);
    again(window);
    probe_cache(window, chosen(window));
}

/// Looks at the display, the marker files and the game processes again.
fn refresh_checks(window: HWND) {
    let Some(c) = with(|s| s.choices.clone()) else { return };
    let display = checks::display(&requested_adapter(&c));
    let co = checks::Coordination::new(&c.coordination_dir);
    let markers = Markers {
        build: co.as_ref().map(checks::Coordination::build_running),
        batch: co.as_ref().map(checks::Coordination::batch_running),
        games: checks::game_processes(),
    };
    with(|s| {
        s.display = Some(display);
        s.markers = markers;
    });
    again(window);
}

pub(super) fn say(window: HWND, text: &str) {
    // SAFETY: NUL-terminated texts.
    unsafe { MessageBoxW(window, wide(text).as_ptr(), wide("Vicity").as_ptr(), MB_OK | MB_ICONWARNING) };
}

/// Yes or no; no unless yes is clicked.
fn ask(window: HWND, text: &str) -> bool {
    // SAFETY: NUL-terminated texts.
    unsafe {
        MessageBoxW(window, wide(text).as_ptr(), wide("Vicity").as_ptr(), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) == IDYES
    }
}

pub(super) fn hide(window: HWND) {
    // SAFETY: our window.
    unsafe { ShowWindow(window, SW_HIDE) };
}

pub(super) fn done(window: HWND, code: u32, job: Job) {
    // SAFETY: a message to our window (gone: not delivered).
    unsafe { PostMessageW(window, DONE, code as WPARAM, job as LPARAM) };
}

/// The runtime build the selector's text names: one it lists (this
/// launcher: none), or a path typed.
fn victory_of(typed: &str, builds: &[Build]) -> String {
    let typed = typed.trim();
    match builds.iter().find(|b| b.label() == typed) {
        Some(b) if b.own => String::new(),
        Some(b) => b.path.to_string_lossy().into_owned(),
        None => typed.trim_matches('"').to_owned(),
    }
}

/// What the window shows, with what is typed in.
fn chosen(window: HWND) -> Choices {
    let typed: Vec<(i32, String)> = FIELDS.iter().map(|&id| (id, text(window, id))).collect();
    with(|s| {
        for (id, t) in &typed {
            let t = t.trim();
            let c = &mut s.choices;
            match *id {
                EXE => c.exe = t.trim_matches('"').to_owned(),
                EXTRA => c.extra = one_line(t),
                VICTORY => c.victory = victory_of(t, &s.builds),
                BLAS => c.blas_mb = t.to_owned(),
                ADAPTER => c.adapter = t.to_owned(),
                COORD => c.coordination_dir = t.trim_matches('"').to_owned(),
                REC_DIR => c.rec_dir = t.trim_matches('"').to_owned(),
                _ => {}
            }
        }
        s.choices.clone()
    })
    .unwrap_or_default()
}

/// Lists the runtime builds next to this launcher and to the game.
fn find_builds(window: HWND) {
    let Some(exe) = with(|s| s.choices.exe.clone()) else { return };
    let own = std::env::current_exe().unwrap_or_default();
    let beside = own.parent().map(Path::to_path_buf).unwrap_or_default();
    let game = Path::new(&exe).parent().map(Path::to_path_buf).unwrap_or_default();
    let builds = checks::builds(&own, &[&beside, &game]);
    // SAFETY: the combo box of our window, NUL-terminated texts.
    unsafe {
        let combo = GetDlgItem(window, VICTORY);
        SendMessageW(combo, CB_RESETCONTENT, 0, 0);
        for b in &builds {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(&b.label()).as_ptr() as LPARAM);
        }
    }
    with(|s| s.builds = builds);
}

fn show(window: HWND, c: Choices) {
    with(|s| s.choices = c);
    let texts: Vec<(i32, String)> =
        with(|s| FIELDS.iter().filter(|&&id| id != PRESET_NAME).map(|&id| (id, field_text(id, s))).collect()).unwrap_or_default();
    for (id, t) in texts {
        set_text(window, id, &t);
    }
    again(window);
}

/// Chooses preset `new` (none: the user's own settings again).
fn select_preset(window: HWND, new: Option<usize>) {
    let current = chosen(window);
    let next = with(|s| {
        if s.preset.is_none() {
            s.own = current.clone();
        }
        s.preset = new;
        s.refusal = None;
        s.preset_choices().unwrap_or_else(|| s.own.clone())
    });
    if let Some(c) = next {
        show(window, c);
        refresh_cache(window);
        refresh_checks(window);
    }
}

/// Saves what is chosen as a preset named in the Advanced tab's field.
fn save_preset(window: HWND) {
    let name = text(window, PRESET_NAME).trim().to_owned();
    if name.is_empty() {
        return say(window, "Type a name for the preset first (the field left of SAVE).");
    }
    let c = chosen(window);
    let Result::Ok(dir) = preset_folder() else { return };
    let path = dir.join(presets::file_name(&name));
    if path.exists() && !ask(window, &format!("{} exists. Write over it?", path.display())) {
        return;
    }
    let note = with(|s| s.preset().map(|p| p.note.clone())).flatten().unwrap_or_default();
    let mut saved = c.clone();
    // (Where the game is is the user's, not the preset's.)
    saved.exe = String::new();
    let written = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, presets::text_of(&saved, &name, &note)));
    if let Err(e) = written {
        return say(window, &format!("{} could not be written: {e}", path.display()));
    }
    let all = presets::all(&dir);
    let at = all.iter().position(|p| p.path == path);
    with(|s| s.presets = all);
    select_preset(window, at);
    set_text(window, PRESET_NAME, "");
    status(window, &format!("Saved as preset {name} ({}).", path.display()));
}

/// Opens a folder in Explorer (made first if it is not there yet).
fn open_folder(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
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
        find_builds(window);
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
    if !with(|s| usable(w.what, s)).unwrap_or(false) {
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
    let left_arrow = x >= w.at[0] + w.at[2] - 50 && x < w.at[0] + w.at[2] - 26;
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
        Kind::BottomLink => {
            if with(|s| s.progress.is_some()).unwrap_or(false) {
                return;
            }
            let missing = with(|s| !Path::new(&s.choices.exe).is_file()).unwrap_or(false);
            if missing {
                browse(window);
            } else {
                switch_tab(window, Tab::Play);
            }
            return;
        }
        Kind::Preset => {
            let Some((len, at)) = with(|s| (s.presets.len() + 1, s.preset.map_or(0, |i| i + 1))) else { return };
            let next = if back || left_arrow { (at + len - 1) % len } else { (at + 1) % len };
            with(|s| s.selected = Some(n));
            select_preset(window, next.checked_sub(1));
            return;
        }
        Kind::Summary => {
            if let What::Sum(i) = w.what {
                switch_tab(window, summary_tab(i));
            }
            return;
        }
        Kind::Field => {
            if let What::Field(id) = w.what {
                with(|s| s.selected = Some(n));
                // SAFETY: a control of our window.
                unsafe { SetFocus(GetDlgItem(window, id)) };
            }
            return;
        }
        Kind::Step => {
            // Clicking the left arrow (`â€¹`) steps back; clicking the right arrow (`â€º`) or value steps forward.
            let back = back || left_arrow;
            with(|s| {
                s.selected = Some(n);
                let (all, at) = values(w.what, &s.choices);
                let len = all.len().max(1);
                choose(w.what, if back { (at + len - 1) % len } else { (at + 1) % len }, &mut s.choices);
            });
            if w.what == What::RayTracing {
                refresh_cache(window);
            }
        }
        Kind::Switch => {
            with(|s| {
                s.selected = Some(n);
                if let Some(b) = switch_of(w.what, &mut s.choices) {
                    *b = !*b;
                    s.flip = Some((w.what, Instant::now()));
                }
            });
            animate(window);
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

/// Moves the keyboard's selection to the next (or previous) thing on the
/// tab that can be used, Start last; into a field's control where it is
/// one.
fn move_focus(window: HWND, back: bool) {
    // SAFETY: plain queries of our own controls.
    let focused = unsafe { GetFocus() };
    let in_field = FIELDS.iter().find_map(|&id| {
        // SAFETY: as above.
        let control = unsafe { GetDlgItem(window, id) };
        let inside = !control.is_null() && (focused == control || unsafe { GetParent(focused) } == control);
        inside.then(|| WIDGETS.iter().position(|w| w.what == What::Field(id))).flatten()
    });
    let Some(next) = with(|s| {
        let order: Vec<usize> = WIDGETS
            .iter()
            .enumerate()
            .filter(|(_, w)| (w.scope == Scope::Tab(s.tab) || w.what == What::Play) && focusable(w.kind) && usable(w.what, s))
            .map(|(n, _)| n)
            .collect();
        if order.is_empty() {
            return None;
        }
        let now = in_field.or(s.selected).and_then(|n| order.iter().position(|&m| m == n));
        let len = order.len();
        let at = match now {
            Some(p) if back => (p + len - 1) % len,
            Some(p) => (p + 1) % len,
            None if back => len - 1,
            None => 0,
        };
        s.selected = Some(order[at]);
        s.keyboard = true;
        Some(order[at])
    })
    .flatten() else {
        return;
    };
    // SAFETY: our window or a control of it.
    unsafe {
        match WIDGETS[next].what {
            What::Field(id) => SetFocus(GetDlgItem(window, id)),
            _ => SetFocus(window),
        };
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
                s.flip = Some((What::InvertY, Instant::now()));
                if c.invert_y { "Mouse Y inverted.".into() } else { "Mouse Y not inverted.".into() }
            }
            What::MouseLook => {
                c.mouse_look = !c.mouse_look;
                s.flip = Some((What::MouseLook, Instant::now()));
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
    animate(window);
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
    let mut anyway = false;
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
                open_folder(&home.join("logs"));
            }
            return;
        }
        What::OpenRec => {
            let dir = with(|s| s.choices.rec_dir.trim().trim_matches('"').to_owned()).unwrap_or_default();
            match (dir.is_empty(), home()) {
                (false, _) => open_folder(Path::new(&dir)),
                (true, Result::Ok(home)) => open_folder(&home.join("rec")),
                (true, Err(_)) => {}
            }
            return;
        }
        What::OpenPresets => {
            if let Result::Ok(dir) = preset_folder() {
                open_folder(&dir);
            }
            return;
        }
        What::OpenLog => {
            if let Some(log) = with(|s| s.last_run.as_ref().and_then(|r| r.log.clone())).flatten() {
                let _ = std::process::Command::new("explorer.exe").arg(format!("/select,{}", log.display())).spawn();
            }
            return;
        }
        What::SavePreset => return save_preset(window),
        What::Shaders => vec![Job::Shaders],
        What::Warm => vec![Job::Warm],
        What::WarmAll => vec![Job::WarmAll],
        What::Play if with(|s| s.progress.is_some()).unwrap_or(false) => {
            cancel();
            status(window, "Cancelling...");
            return;
        }
        What::StartAnyway => {
            let why = with(|s| s.refusal.as_ref().map(|r| r.text.clone())).flatten().unwrap_or_default();
            if !ask(window, &format!("{why}\n\nStart anyway?")) {
                return;
            }
            anyway = true;
            let mut jobs = preparation(&chosen(window));
            jobs.push(Job::Play);
            jobs
        }
        What::Play => {
            let mut jobs = preparation(&chosen(window));
            jobs.push(Job::Play);
            jobs
        }
        _ => return,
    };
    let c = chosen(window);
    if !Path::new(&c.exe).is_file() {
        return say(window, &format!("Choose the game's {TITLE} first (or put this program into its folder)."));
    }
    let (own, preset) = with(|s| {
        s.refusal = None;
        (s.own_now(), s.preset().map(|p| p.path.clone()))
    })
    .unwrap_or_default();
    if let Err(e) = keep(&own, preset.as_deref()) {
        say(window, &format!("The settings could not be saved: {e:#}"));
    }
    again(window);
    start(window, jobs, c, anyway);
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
            // A click on the top or bottom bar (another tab, Start, close)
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
                if prev != now {
                    s.keyboard = false;
                    s.hot_since = now.map(|_| Instant::now());
                }
                prev != now
            })
            .unwrap_or(false);
            if changed {
                again(window);
                animate(window);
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
                if !back || matches!(WIDGETS[n].kind, Kind::Step | Kind::Bind | Kind::Preset) {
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
                        usable(w.what, s)
                    })
                })
                .unwrap_or(false)
            };
            // SAFETY: a standard system cursor.
            unsafe { SetCursor(LoadCursorW(null_mut(), if hand { IDC_HAND } else { IDC_ARROW })) };
            1
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            static BRUSH: OnceLock<usize> = OnceLock::new();
            // SAFETY: the control's own device context; a brush for the process's life.
            unsafe {
                SetTextColor(w as HDC, colour(INK));
                SetBkColor(w as HDC, colour(FIELD_RGB));
                *BRUSH.get_or_init(|| CreateSolidBrush(colour(FIELD_RGB)) as usize) as LRESULT
            }
        }
        WM_COMMAND => {
            let (id, code) = ((w & 0xffff) as i32, (w >> 16) as u32);
            if id == VICTORY && code == CBN_SELCHANGE {
                // (The field's text is the list's only after this message.)
                // SAFETY: the combo box of our window.
                let at = unsafe { SendMessageW(GetDlgItem(window, VICTORY), CB_GETCURSEL, 0, 0) };
                with(|s| {
                    if let Some(b) = usize::try_from(at).ok().and_then(|i| s.builds.get(i)) {
                        s.choices.victory = if b.own { String::new() } else { b.path.to_string_lossy().into_owned() };
                    }
                });
                refresh_cache(window);
            } else if id == EXE && code == EN_CHANGE {
                // Keep bottom bar status live as the user edits the game path.
                let exe = text(window, EXE);
                with(|s| s.choices.exe = exe.trim().trim_matches('"').to_owned());
                again(window);
            } else if code == EN_KILLFOCUS || code == CBN_KILLFOCUS {
                chosen(window);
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
        WM_KEYDOWN if w == usize::from(VK_TAB) => {
            // SAFETY: the state of a key.
            let shift = unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
            move_focus(window, shift);
            0
        }
        WM_KEYDOWN if w == usize::from(VK_SPACE) || w == usize::from(VK_LEFT) || w == usize::from(VK_RIGHT) => {
            let picked = with(|s| s.selected.filter(|&n| WIDGETS[n].scope == Scope::Tab(s.tab) || WIDGETS[n].what == What::Play)).flatten();
            if let Some(n) = picked {
                let steps = matches!(WIDGETS[n].kind, Kind::Step | Kind::Preset | Kind::Switch);
                if w == usize::from(VK_SPACE) || steps {
                    let [x, _, wide, _] = WIDGETS[n].at;
                    with(|s| s.keyboard = true);
                    pressed(window, n, x + wide / 2, w == usize::from(VK_LEFT));
                }
            }
            0
        }
        WM_KEYDOWN if w == usize::from(VK_ESCAPE) => {
            let on_play = with(|s| s.tab == Tab::Play).unwrap_or(true);
            if on_play {
                // SAFETY: a message to our window.
                unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
            } else {
                switch_tab(window, Tab::Play);
            }
            0
        }
        WM_KEYDOWN if w == usize::from(b'Q') || w == usize::from(b'E') => {
            if let Some(cur) = with(|s| s.tab) {
                switch_tab(window, if w == usize::from(b'Q') { cur.prev() } else { cur.next() });
            }
            0
        }
        WM_TIMER if w == ANIM_TIMER => {
            again(window);
            if !with(|s| s.moving()).unwrap_or(false) {
                // (The frame asked for above is the last one.)
                // SAFETY: a timer of our window.
                unsafe { KillTimer(window, ANIM_TIMER) };
            }
            0
        }
        WM_TIMER if w == CHECKS_TIMER => {
            // SAFETY: a query of our window.
            let visible = unsafe { IsWindowVisible(window) } != 0;
            if visible && !BUSY.load(Ordering::Acquire) && with(|s| s.tab == Tab::Play).unwrap_or(false) {
                refresh_checks(window);
            }
            0
        }
        START_NOW => {
            act(window, What::Play);
            0
        }
        DONE => {
            let (code, play) = (w as u32, l == Job::Play as LPARAM);
            let preset_on = with(|s| s.preset.is_some()).unwrap_or(false);
            if preset_on {
                // The user's own choices stay as they were: what the game's
                // menu saved during the preset's run is put back.
                let (own, path) = with(|s| (s.own.clone(), s.preset().map(|p| p.path.clone()))).unwrap_or_default();
                let _ = keep(&own, path.as_deref());
            } else {
                show(window, kept());
            }
            refresh_cache(window);
            refresh_checks(window);
            // SAFETY: our window.
            unsafe {
                ShowWindow(window, SW_SHOW);
                SetForegroundWindow(window);
            }
            match code {
                0 => status(window, if play { "The game has ended." } else { "Done." }),
                CANCELLED_CODE => status(window, "Cancelled."),
                REFUSED_CODE => {
                    switch_tab(window, Tab::Play);
                    status(window, "Not started: the Play tab says why.");
                }
                u32::MAX => status(window, "Not started."),
                _ => status(window, &format!("Ended with {code:#010X}. Check logs: launcher-output.txt and the newest play log.")),
            }
            0
        }
        WM_CLOSE => {
            if BUSY.load(Ordering::Acquire) {
                let msg = if with(|s| s.progress.is_some()).unwrap_or(false) {
                    "Something is being prepared, or a measurement run waited for. Click Cancel first, or wait for it to finish."
                } else {
                    "Wait until what is running has ended (or close its window)."
                };
                say(window, msg);
                return 0;
            }
            chosen(window);
            let (own, preset) = with(|s| (s.own_now(), s.preset().map(|p| p.path.clone()))).unwrap_or_default();
            let _ = keep(&own, preset.as_deref());
            // SAFETY: our window.
            unsafe { DestroyWindow(window) };
            0
        }
        WM_DESTROY => {
            checks::let_go();
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: as the system called us.
        _ => unsafe { DefWindowProcW(window, message, w, l) },
    }
}

/// The fields typed into (shown only on the tab that owns them).
fn edits(window: HWND) {
    for id in FIELDS {
        let [x, y, w, h] = edit_rect(id);
        let (class, style) = match id {
            VICTORY => ("COMBOBOX", WS_CHILD | WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWN as u32 | CBS_AUTOHSCROLL as u32),
            EXTRA => (
                "EDIT",
                WS_CHILD | WS_TABSTOP | WS_VSCROLL | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_WANTRETURN as u32,
            ),
            _ => ("EDIT", WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL as u32),
        };
        // SAFETY: a control in our window, with a font for the process's life.
        unsafe {
            let edit = CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide("").as_ptr(),
                style,
                px(x),
                px(y),
                px(w),
                px(h),
                window,
                id as usize as _,
                GetModuleHandleW(null()),
                null(),
            );
            let size = if id == EXE { 14 } else { 13 };
            let font = CreateFontW(-px(size), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            SendMessageW(edit, WM_SETFONT, font as usize, 1);
            if id == VICTORY {
                SetWindowTheme(edit, wide("DarkMode_CFD").as_ptr(), null());
                // The closed box as tall as its frame.
                let frame = WIDGETS.iter().find(|w| w.what == What::Field(VICTORY)).map_or(36, |w| field_frame(w)[3]);
                SendMessageW(edit, CB_SETITEMHEIGHT, usize::MAX, px(frame - 8) as LPARAM);
            } else {
                SendMessageW(edit, EM_SETCUEBANNER, 1, wide(cue(id)).as_ptr() as isize);
            }
            EnableWindow(edit, 1);
        }
    }
}

/// The app icon at `size` pixels square (kept for the process's life).
fn window_icon(size: i32) -> HICON {
    let logo = assets().logo;
    if logo == 0 || size <= 0 {
        return null_mut();
    }
    const ARGB32: i32 = 0x0026_200A;
    let mut icon = null_mut();
    // SAFETY: a bitmap and graphics of ours, released here; the icon made
    // from them is the window's.
    unsafe {
        let mut bitmap = null_mut();
        if GdipCreateBitmapFromScan0(size, size, 0, ARGB32, null(), &mut bitmap) != Ok || bitmap.is_null() {
            return null_mut();
        }
        let mut graphics = null_mut();
        if GdipGetImageGraphicsContext(bitmap.cast(), &mut graphics) == Ok {
            GdipSetInterpolationMode(graphics, InterpolationModeHighQualityBicubic);
            GdipSetPixelOffsetMode(graphics, PixelOffsetModeHighQuality);
            GdipDrawImageRectI(graphics, logo as *mut GpImage, 0, 0, size, size);
            GdipDeleteGraphics(graphics);
            GdipCreateHICONFromBitmap(bitmap, &mut icon);
        }
        GdipDisposeImage(bitmap.cast());
    }
    icon
}

/// What the window opens with (`victory launcher --preset ... [--start]`).
#[derive(Default)]
pub(super) struct Open {
    pub preset: Option<Preset>,
    pub start: bool,
}

/// Shows the launcher until it is closed.
pub(super) fn run(open: Open) -> Result<()> {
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
    let own = kept();
    let ready = if own.exe.is_empty() { "Choose the game's executable to begin." } else { "Ready." };
    let mut state = State::new(own.clone(), Tab::Play);
    state.status = ready.to_owned();
    state.controls = kept_controls();
    state.presets = preset_folder().map(|d| presets::all(&d)).unwrap_or_default();
    // The preset asked for, else the one chosen last; one from elsewhere
    // joins the list.
    if let Some(p) = open.preset.or_else(kept_preset) {
        let at = state.presets.iter().position(|q| q.path == p.path).unwrap_or_else(|| {
            state.presets.push(p.clone());
            state.presets.len() - 1
        });
        state.preset = Some(at);
        state.choices = state.preset_choices().unwrap_or(own);
    }
    let first = state.choices.clone();
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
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
        let name = wide("Vicity");
        let window =
            CreateWindowExW(0, class.as_ptr(), name.as_ptr(), style, x, y, w, h, null_mut(), null_mut(), instance, null());
        anyhow::ensure!(!window.is_null(), "the launcher's window could not be made");
        // Windows 11 rounded corners and a dark border; the app icon.
        let corner_round = 2i32; // DWMWCP_ROUND
        let border = colour(0x2a2633);
        for (kind, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
            let icon = window_icon(GetSystemMetrics(metric));
            if !icon.is_null() {
                SendMessageW(window, WM_SETICON, kind as WPARAM, icon as LPARAM);
            }
        }
        DwmSetWindowAttribute(window, 33, (&raw const corner_round).cast(), 4);
        DwmSetWindowAttribute(window, 34, (&raw const border).cast(), 4);
        edits(window);
        sync_edits(window, Tab::Play);
        find_builds(window);
        show(window, first);
        refresh_cache(window);
        refresh_checks(window);
        SetTimer(window, CHECKS_TIMER, 4000, None);
        ShowWindow(window, SW_SHOW);
        if open.start {
            PostMessageW(window, START_NOW, 0, 0);
        }
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            // Return, Escape and Tab in a field go to the window (Return in
            // the extra settings makes a new line); Q/E stay free for typing.
            if message.message == WM_KEYDOWN && message.hwnd != window {
                let key = message.wParam;
                let multiline = message.hwnd == GetDlgItem(window, EXTRA);
                if (key == usize::from(VK_RETURN) && !multiline) || key == usize::from(VK_ESCAPE) || key == usize::from(VK_TAB) {
                    SendMessageW(window, WM_KEYDOWN, message.wParam, message.lParam);
                    continue;
                }
            }
            // (Their characters too: no beep, no tab typed.)
            if message.message == WM_CHAR && message.hwnd != window && (message.wParam == 9 || message.wParam == 27) {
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

    thread_local! {
        /// How long ago every motion started, while set.
        pub(super) static FROZEN_MS: std::cell::Cell<Option<f32>> = const { std::cell::Cell::new(None) };
    }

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
                // What a tab shows stays between the bars.
                if a.scope != Scope::Global {
                    assert!(y >= TOP_H && y + h <= BOTTOM_Y, "{tab:?} {:?}", a.what);
                }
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
        // Every field has its widget, and its control lies inside it.
        for id in FIELDS {
            let w = WIDGETS.iter().find(|w| w.what == What::Field(id)).expect("a field's widget");
            let [x, y, wide, h] = edit_rect(id);
            let [fx, fy, fw, fh] = w.at;
            assert!(x >= fx && x + wide <= fx + fw, "{id}");
            if id != VICTORY {
                assert!(y >= fy && y + h <= fy + fh, "{id}");
            }
        }
    }

    #[test]
    fn the_keyboard_goes_through_each_tab_in_order() {
        // Each tab's things can be reached, top to bottom, left column
        // first; the summary lines open the tab they are chosen on.
        for tab in Tab::ALL {
            let order: Vec<&Widget> = WIDGETS.iter().filter(|w| w.scope == Scope::Tab(tab) && focusable(w.kind)).collect();
            assert!(!order.is_empty(), "{tab:?}");
        }
        let play: Vec<What> =
            WIDGETS.iter().filter(|w| w.scope == Scope::Tab(Tab::Play) && focusable(w.kind)).map(|w| w.what).collect();
        assert_eq!(play[0], What::Preset);
        assert_eq!(play[1], What::Sum(0));
        assert_eq!(summary_tab(0), Tab::Advanced);
        assert_eq!(summary_tab(1), Tab::Picture);
        assert_eq!(summary_tab(4), Tab::Tools);
        assert_eq!((Tab::Play.prev(), Tab::Advanced.next()), (Tab::Advanced, Tab::Play));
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
        // The pad effects are on this tab only.
        let pad: Vec<&Widget> = WIDGETS.iter().filter(|w| w.what == What::Pad).collect();
        assert_eq!(pad.len(), 1);
        assert_eq!(pad[0].scope, Scope::Tab(Tab::PlayStation));
    }

    #[test]
    fn a_row_takes_the_keys_pressed_for_it() {
        let mut s = State::new(Choices::default(), Tab::Controls);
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
            What::RayTracing,
            What::Stats,
            What::Prepare,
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
        assert_eq!(values(What::Cap, &Choices { cap: "25".into(), ..Choices::default() }).1, 1);
    }

    #[test]
    fn preset_fov_overrides_both_own_angles() {
        let own = Choices { foot_fov: 4, vehicle_fov: 5, ..Choices::default() };
        for (text, foot, vehicle) in [("", "title", "follow"), ("foot_fov=105\nvehicle_fov=title", "105", "title")] {
            let preset = presets::parse(text, Path::new("camera.txt"));
            let child = with_game(&preset, &own).settings(false);
            assert_eq!(child["VICTORY_FOOT_FOV"], foot);
            assert_eq!(child["VICTORY_VEHICLE_FOV"], vehicle);
        }
    }

    #[test]
    fn preset_camera_is_passed_to_the_child() {
        for (own_camera, preset, expected) in [(true, "", "0"), (false, "first_person=1", "1")] {
            let own = Choices { first_person: own_camera, ..Choices::default() };
            let mut s = State::new(own.clone(), Tab::Play);
            s.presets.push(presets::parse(preset, Path::new("camera.txt")));
            s.preset = Some(0);
            s.choices = s.preset_choices().unwrap();
            assert_eq!(s.choices.settings(false)["VICTORY_FIRST_PERSON"], expected);
            assert_eq!(s.own_now(), own);
        }
    }

    #[test]
    fn the_play_tab_says_what_will_run_and_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walk-hw.txt");
        std::fs::write(&path, "name=walk-hw\nnote=Walk.\nrt=hardware\ncap=60\nrecord=1\nrec_dir=D:\\r\nprepare=warm\nbogus=1\n").unwrap();
        let own = Choices { exe: r"C:\g\game_scarlett_master.exe".into(), framegen: true, fsr: 2, ..Choices::default() };
        let mut s = State::new(own.clone(), Tab::Play);
        s.presets = presets::all(dir.path());
        s.preset = Some(0);
        s.choices = s.preset_choices().unwrap();
        // The game stays the user's; the rest is the preset's.
        assert_eq!(s.choices.exe, own.exe);
        assert!(!s.choices.framegen);
        assert!(s.changes().is_empty());
        let lines = summary_lines(&s);
        assert!(lines[1].starts_with("Hardware"), "{}", lines[1]);
        assert!(lines[3].starts_with("60 fps"), "{}", lines[3]);
        assert!(!lines[3].contains("stats") && !lines[3].contains("counter"), "{}", lines[3]);
        assert!(lines[4].starts_with("Warm the pipelines used"), "{}", lines[4]);
        assert!(lines[5].contains(r"inputs recorded to D:\r"), "{}", lines[5]);
        assert_eq!(s.preset().unwrap().unknown, ["bogus"]);
        // A change here is shown as one, and the user's own stay as they were.
        s.choices.framegen = true;
        s.choices.fsr = 1;
        assert_eq!(s.changes(), ["upscaler: FSR Native AA (no upscaling) (preset: Game's own upscaler)", "frame generation: on (preset: off)"]);
        assert_eq!(s.own_now(), own);
        // A build listed is chosen by its line; a path typed as it is.
        let builds = vec![
            Build { path: r"D:\x\victory.exe".into(), date: "2026-12-05 10:00".into(), own: true },
            Build { path: r"D:\x\victory-plain.exe".into(), date: "2026-12-04 09:00".into(), own: false },
        ];
        assert_eq!(victory_of(&builds[0].label(), &builds), "");
        assert_eq!(victory_of(&builds[1].label(), &builds), r"D:\x\victory-plain.exe");
        assert_eq!(victory_of(r#" "E:\y\victory-hwrt.exe" "#, &builds), r"E:\y\victory-hwrt.exe");
    }

    /// Draws `state` the way the window does, into a 32-bit DIB; with a
    /// `png` path, saves it there.
    fn render(state: &State, png: Option<&Path>) {
        let (width, height) = (px(WIDTH), px(HEIGHT));
        // SAFETY: headless 32-bit DIB render via our exact `draw()` path; GDI+
        // is started by the caller.
        unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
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
            fits(&canvas);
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
                assert_eq!(GdipCreateBitmapFromScan0(width, height, width * 4, RGB32, bits as *const u8, &mut bitmap), Ok);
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

    /// The labels drawn in a fixed room fit it whole (at the DPI drawn at).
    fn fits(c: &Canvas) {
        let dpi = DPI.load(Ordering::Relaxed);
        for w in &WIDGETS {
            let (room, size, weight) = match w.kind {
                Kind::Tab => (w.at[2] - 10, 13, 700),
                Kind::Button => (w.at[2] - 10, if w.what == What::Play { 18 } else { 12 }, if w.what == What::Play { 700 } else { 600 }),
                Kind::Step => (204, 14, 600),
                Kind::Switch => (w.at[2] - 80, 14, 600),
                Kind::Field if !w.label.is_empty() => (160, 13, 600),
                Kind::Summary => (138, 11, 700),
                _ => continue,
            };
            let width = c.text_width(w.label, size, weight);
            assert!(width <= room, "{:?} \"{}\" is {width} wide at {dpi} DPI, room {room}", w.what, w.label);
        }
        for check in ["DISPLAY", "BUILD", "MEASUREMENT", "SHADER CACHE", "GAME"] {
            assert!(c.text_width(check, 11, 700) <= 106, "{check} at {dpi} DPI");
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
        assert_ne!(a.logo, 0, "embedded Vicity logo PNG did not decode");
        let (_, logo_w, logo_h) = decode_bitmap(LOGO_BYTES);
        assert!(logo_w >= 256 && logo_w == logo_h, "the app icon is square, 256 or more");

        let dump_dir = std::env::var_os("VICTORY_LAUNCHER_SHOTS").map(std::path::PathBuf::from);
        let shot = |name: &str| dump_dir.as_ref().map(|d| d.join(format!("{name}.png")));
        // A game's folder with its runtime builds (empty files), so that
        // what is drawn is found.
        let game_dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = game_dir.path().join(name);
            std::fs::write(&path, b"").unwrap();
            path
        };
        let game = file(TITLE);
        let (own_build, plain, hwrt) = (file("victory.exe"), file("victory-plain.exe"), file("victory-hwrt.exe"));
        let own = Choices {
            exe: game.to_string_lossy().into_owned(),
            victory: own_build.to_string_lossy().into_owned(),
            fsr: 1,
            fsr4: true,
            framegen: true,
            cap: "33.333".into(),
            output: 1,
            ..Choices::default()
        };
        let warm = CacheHealth::Warm(crate::launcher::CacheCounts {
            shaders_fresh: true,
            shaders_any: true,
            shaders_count: 15_000,
            used_total: 2_100,
            used_missing: 0,
            known_total: 84_000,
            known_missing: 81_900,
        });
        let builds = vec![
            Build { path: own_build, date: "2026-12-05 14:02".into(), own: true },
            Build { path: plain.clone(), date: "2026-12-05 02:11".into(), own: false },
            Build { path: hwrt, date: "2026-12-03 22:40".into(), own: false },
        ];
        let state = |tab: Tab| {
            let mut s = State::new(own.clone(), tab);
            s.selected = first_inspectable(tab);
            s.status = "Ready.".into();
            s.cache = warm;
            s.builds = builds.clone();
            s.display = Some(Display::Same { adapter: "AMD Radeon RX 9070".into() });
            s.markers = Markers { build: Some(false), batch: Some(false), games: Vec::new() };
            s
        };
        let dir = tempfile::tempdir().unwrap();
        let hw = dir.path().join("walk-hw.txt");
        std::fs::write(
            &hw,
            format!(
                "name=walk-hw\nnote=Walk or drive around for a few minutes, then close the game.\n\
                 victory={}\nrt=hardware\nadapter=RX 9070\ncap=60\nfsr_profile=off\n\
                 record=1\nrec_dir=D:\\victory-runs\\rec\ncoordination_dir=D:\\victory-runs\nprepare=warm\nthreads=script\n",
                plain.display()
            ),
        )
        .unwrap();
        let with_preset = |tab: Tab| {
            let mut s = state(tab);
            s.presets = presets::all(dir.path());
            s.preset = Some(0);
            s.choices = s.preset_choices().unwrap();
            s
        };
        let last = LastRun {
            secs: 412,
            code: 0,
            log: Some(r"C:\Users\me\AppData\Local\revictory\logs\play-20261205-142233-fast-softpages-hwrt.log".into()),
            median_fps: Some(57.9),
        };

        for dpi in [96, 120, 144] {
            DPI.store(dpi, Ordering::Relaxed);
            let at = if dpi == 96 { String::new() } else { format!("-{}", dpi * 100 / 96) };
            for tab in Tab::ALL {
                let name = format!("{}{at}", format!("{tab:?}").to_ascii_lowercase());
                render(&state(tab), shot(&name).as_deref());
            }
            // A preset chosen, then changed here, with a run behind it.
            let mut chosen = with_preset(Tab::Play);
            chosen.last_run = Some(last.clone());
            render(&chosen, shot(&format!("play-preset{at}")).as_deref());
            chosen.choices.framegen = true;
            chosen.choices.fsr = 1;
            chosen.choices.cap = "33.333".into();
            chosen.hot = WIDGETS.iter().position(|w| w.what == What::Preset);
            render(&chosen, shot(&format!("play-preset-changed{at}")).as_deref());
        }
        DPI.store(96, Ordering::Relaxed);

        // A start refused by the display check.
        let mut refused = with_preset(Tab::Play);
        let across = Display::Across { render: "AMD Radeon RX 9070".into(), owner: "NVIDIA GeForce RTX 3060".into() };
        refused.refusal = Some(Refusal { display: true, text: across.why() });
        refused.display = Some(across);
        refused.status = "Not started: the Play tab says why.".into();
        render(&refused, shot("play-refused").as_deref());
        // Refused for a build running (no start anyway).
        let mut building = with_preset(Tab::Play);
        building.markers.build = Some(true);
        building.refusal = Some(Refusal {
            display: false,
            text: "A build is running (D:\\victory-runs\\build-ok is there). Start again when it has finished.".into(),
        });
        render(&building, shot("play-refused-build").as_deref());
        // The keyboard on the Picture tab, and the Advanced tab with a preset.
        let mut keys = state(Tab::Picture);
        keys.keyboard = true;
        keys.selected = WIDGETS.iter().position(|w| w.what == What::RayTracing);
        render(&keys, shot("picture-keyboard").as_deref());
        let mut advanced = with_preset(Tab::Advanced);
        advanced.choices.extra = "VICTORY_HW_RT_STATS=1; VICTORY_TIMING=1".into();
        advanced.choices.blas_mb = "1200".into();
        render(&advanced, shot("advanced-preset").as_deref());

        // Also exercise the stale-cache alert and live progress bar + CANCEL
        // button paths, and a run waited for.
        let mut stale = state(Tab::Tools);
        stale.cache = CacheHealth::NeedsWork(crate::launcher::CacheCounts {
            shaders_fresh: false,
            shaders_any: true,
            shaders_count: 0,
            used_total: 2_100,
            used_missing: 1_842,
            known_total: 84_000,
            known_missing: 84_000,
        });
        render(&stale, shot("tools-stale").as_deref());
        let mut busy = state(Tab::Play);
        busy.selected = None;
        busy.status = "Warming the pipelines you have used ...".into();
        busy.cache = CacheHealth::Checking;
        busy.progress = Some(Progress {
            step: 2,
            steps: 2,
            title: "Warming the pipelines you have used".into(),
            done: 1_280,
            total: 2_000,
            detail: "1,280 / 2,000  \u{00b7}  420 cached, 860 compiled  \u{00b7}  14s".into(),
        });
        render(&busy, shot("play-progress").as_deref());
        let mut waiting = with_preset(Tab::Play);
        waiting.markers.games = vec!["victory-hwrt.exe".into()];
        waiting.progress = Some(Progress {
            step: 1,
            steps: 3,
            title: "Waiting for a measurement run to end".into(),
            done: 0,
            total: 0,
            detail: "victory-hwrt.exe runs; D:\\victory-runs\\stop asks it to end  \u{00b7}  CANCEL gives up".into(),
        });
        render(&waiting, shot("play-waiting").as_deref());

        // The Controls tab: a stick row waiting for its second key, with a
        // binding left with no key and one with three; a row hovered with
        // a note of the last change.
        let mut keys = Controls::default();
        let view = Controls::index("view").unwrap();
        let a_button = Controls::index("a").unwrap();
        keys.set_first(a_button, b'M');
        keys.add_extra(a_button, 0x05);
        assert!(keys.keys[view].is_empty());
        let mut capture = state(Tab::Controls);
        capture.controls = keys.clone();
        capture.capture = Some(Capture { row: 4, step: 1, extra: false, since: Instant::now() });
        capture.controls_note = "Move forward: W".into();
        render(&capture, shot("controls-capture").as_deref());
        let mut hovered = state(Tab::Controls);
        hovered.controls = keys;
        hovered.hot = WIDGETS.iter().position(|w| w.what == What::Bind(15));
        hovered.controls_note = "Jump / Climb: M (taken from Map, which has no key now)".into();
        render(&hovered, shot("controls-hover").as_deref());

        // Motion: a frame of a tab change (the underline on its way, the
        // page fading in), and Start hovered.
        let mut sliding = state(Tab::Picture);
        sliding.tab_from = Some(Tab::Play);
        sliding.tab_since = Some(Instant::now());
        FROZEN_MS.with(|f| f.set(Some(40.0)));
        render(&sliding, shot("motion-tab").as_deref());
        FROZEN_MS.with(|f| f.set(None));
        let mut start = with_preset(Tab::Play);
        start.hot = WIDGETS.iter().position(|w| w.what == What::Play);
        render(&start, shot("play-start-hover").as_deref());

        // The PS5 PAD tab with the DualSense's effects on, a row hovered.
        let mut playstation = state(Tab::PlayStation);
        playstation.choices.pad = 1;
        playstation.hot = WIDGETS.iter().position(|w| w.what == What::PsRow(12));
        render(&playstation, shot("playstation-hover").as_deref());
    }
}
