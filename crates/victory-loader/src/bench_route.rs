//! The benchmark routes (`VICTORY_BENCH_ROUTE=downtown|drive|night`, or
//! `file:<path>` for a route read from a file): once the player is in the
//! world, the game's own script natives take the player along a fixed route,
//! so every run sees the same places the same way. Off, and nothing hooked,
//! without the variable. `VICTORY_BENCH_ROUTE_RECORD=<file>` instead writes
//! the player's position every 2 s to a file that is a route as it stands
//! (the owner plays the route once); no route runs then. The file format and
//! the recorder's lines: [`plan`].
//!
//! Ported from VIctory-xmem 2d1a3ec ("Benchmark routes"; the start over the
//! route's own ground, the time-based ground smoothing and the drive's two
//! waypoints from its revision 24abbb2), whose way of
//! calling the game's script natives follows ViceHook (MIT). Its benchmark
//! timing (`VICTORY_BENCH`, `bench_stats.txt`) is left out: here the run is
//! measured by `scripts\gate.ps1` from the log's frame lines, and the route
//! only says when it starts and how it goes.
//!
//! The game's scripts call natives through handlers `void(NativeContext*)`,
//! arguments and results in 8-byte cells (an entity or a vector takes two).
//! The handlers used here are found by their offsets in game_scarlett_master
//! 1.0.2.1, and each is checked to be the native expected before anything is
//! hooked: a handler opens with `cmp dword [rcx+10h], 0` (the argument count)
//! and a `js` to a cold block that writes the native's 64-bit id with `mov
//! r64, imm64`, which must be the id asked for. Two helper functions the
//! vehicle spawn calls are checked by their first bytes. One differs: the
//! route is off, nothing is hooked, and one line names the offset.
//!
//! The route runs on the game's script update path: PLAYER_PED_ID's handler
//! is detoured (`title_buffers::apply`: its first whole instructions into a
//! trampoline, a jump to ours over them), as nearly every game script calls
//! it every frame. Once per game frame (GET_FRAME_COUNT changes), and always
//! in the same game script thread (GET_ID_OF_THIS_THREAD; elected as the one
//! that calls on the most frames, as many entity flags belong to the script
//! thread that set them), the route takes one step. Every native call goes
//! through a guard with an exception handler of its own: a fault in the
//! game's code stops the route with a log line instead of the game.
//!
//! It starts by itself: once the world is in (the scripted input's play
//! clock has started, where scripted input runs) and the player ped exists,
//! after `VICTORY_BENCH_ROUTE_AFTER_S` more seconds of both (20 by default);
//! the pad is never read or pressed. Then it loops until the process ends.
//!
//! Vehicles are made with the game's asynchronous create native, as
//! ViceHook's `spawn.cpp` does: the calling script program's token for the
//! vehicle create task type, the task held strongly until it is done, the
//! vehicle then taken out of it.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD, RtlUnwindEx};

pub mod plan;

use plan::{AtEnd, Mode, Path, Plan, Point, Vehicle};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery};

// ---------------------------------------------------------------------------
// What is asked
// ---------------------------------------------------------------------------

/// A fixed route (`VICTORY_BENCH_ROUTE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// `downtown`: a noclip flight around a 2400 m square over the city's
    /// densest blocks, 40 m over the smoothed ground, the camera sweeping.
    Downtown,
    /// `drive`: the game's AI drives the player's car between fixed
    /// waypoints on the roads in the hills and back, with traffic.
    Drive,
    /// `night`: the downtown flight at 23:00 (street and window lights, their
    /// reflections: the card's heaviest case).
    Night,
    /// `file:<path>`: a route read from a file ([`plan`]; the one in [`PLAN`]).
    File,
    /// `VICTORY_BENCH_ROUTE_RECORD`: no route, the player's position written
    /// every 2 s.
    Record,
}

impl Route {
    /// The route `name` names (case and spaces ignored), if any.
    pub fn parse(name: &str) -> Option<Route> {
        match name.trim().to_ascii_lowercase().as_str() {
            "downtown" => Some(Route::Downtown),
            "drive" => Some(Route::Drive),
            "night" => Some(Route::Night),
            _ => None,
        }
    }

    /// Its name, as `VICTORY_BENCH_ROUTE` takes it.
    pub fn name(self) -> &'static str {
        match self {
            Route::Downtown => "downtown",
            Route::Drive => "drive",
            Route::Night => "night",
            Route::File => route_name(),
            Route::Record => "record",
        }
    }

    /// Whether it is the flight (downtown's square).
    pub fn flies(self) -> bool {
        matches!(self, Route::Downtown | Route::Night)
    }

    /// The hour the clock is set to and held at.
    pub fn hour(self) -> i32 {
        match self {
            Route::Night => 23,
            Route::File => PLAN.get().map_or(12, |p| p.hour),
            _ => 12,
        }
    }
}

/// The weather held by default (the name the fork's runs held).
pub const WEATHER: &str = "sunny";

/// `VICTORY_BENCH_ROUTE_WEATHER`: a weather type's name (letters, digits,
/// `_`; lower-cased), and the game's hash of it; anything else the default.
pub fn parse_weather(set: Option<&str>) -> (String, u32) {
    let name = set
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .unwrap_or_else(|| WEATHER.to_owned());
    let hash = joaat(name.as_bytes());
    (name, hash)
}

/// `VICTORY_BENCH_ROUTE_TASK`: whether the flight gives the player a driving
/// task (off unless `1`: in batch 109 it did not keep the game's idle camera
/// away).
pub fn parse_task(set: Option<&str>) -> bool {
    set.is_some_and(|v| v.trim() == "1")
}

/// Seconds from the world being in (and the player in it) to the route's
/// start, by default.
pub const AFTER_S: f64 = 20.0;

/// `VICTORY_BENCH_ROUTE_AFTER_S`: seconds, 0 to 3600; anything else the
/// default.
pub fn parse_after(set: Option<&str>) -> f64 {
    set.and_then(|v| v.trim().parse::<f64>().ok()).filter(|s| s.is_finite() && (0.0..=3600.0).contains(s)).unwrap_or(AFTER_S)
}

/// `VICTORY_BENCH_ROUTE_SPEED`: the downtown flight's speed in m/s, 5 to
/// 120; anything else the default ([`DOWNTOWN_SPEED`]).
pub fn parse_speed(set: Option<&str>) -> f32 {
    set.and_then(|v| v.trim().parse::<f32>().ok()).filter(|s| s.is_finite() && (5.0..=120.0).contains(s)).unwrap_or(DOWNTOWN_SPEED)
}

// ---------------------------------------------------------------------------
// The routes' geometry (absolute map metres; the game's headings are
// degrees, 0 north, counter-clockwise)
// ---------------------------------------------------------------------------

/// The `downtown` flight: the square's corner (x, y), the ground height the
/// flight is measured from where the ground has not streamed in yet, the
/// side, the speed in m/s and the height over the ground.
pub const DOWNTOWN_CORNER: (f32, f32) = (-2600.0, -1000.0);
pub const DOWNTOWN_GROUND: f32 = 5.0;
pub const DOWNTOWN_SIDE: f32 = 2400.0;
pub const DOWNTOWN_SPEED: f32 = 30.0;
pub const DOWNTOWN_UP: f32 = 40.0;
/// The time constant of the flight's ground-follow smoothing, in seconds
/// (as the fork's revision 24abbb2: about the old 5 % a frame at 60 fps,
/// but the same path at any frame rate).
pub const GROUND_TAU: f32 = 0.33;

/// The `drive` route's waypoints (x, y), driven in order and around again;
/// the car starts at the first, facing the second. The fork's revision
/// 24abbb2: the second is a vehicle-node point, the car turns there and
/// comes back. (Its first loop, (-2399, 7172) and (-2566, 7202), left the
/// road network into trees: batch 108's car stood 3 minutes against one.)
pub const DRIVE_WAYPOINTS: [(f32, f32); 2] = [(-2556.0, 6948.0), (-2405.0, 6862.5)];

/// The heading of travel from `from` to `to`.
pub fn heading(from: (f32, f32), to: (f32, f32)) -> f32 {
    (-(to.0 - from.0)).atan2(to.1 - from.1).to_degrees()
}

/// Where the `downtown` flight is `seconds` after it started at `speed`:
/// (x, y), the heading, and the laps completed. Corner, then +x, +y, back
/// -x, -y.
pub fn downtown_at(seconds: f32, speed: f32) -> ((f32, f32), f32, u32) {
    let side = DOWNTOWN_SIDE;
    let corners = [(0.0, 0.0), (side, 0.0), (side, side), (0.0, side), (0.0, 0.0)];
    let travelled = seconds.max(0.0) * speed;
    let d = travelled % (4.0 * side);
    let leg = ((d / side) as usize).min(3);
    let f = (d - leg as f32 * side) / side;
    let (a, b) = (corners[leg], corners[leg + 1]);
    let (x0, y0) = DOWNTOWN_CORNER;
    let at = (x0 + a.0 + (b.0 - a.0) * f, y0 + a.1 + (b.1 - a.1) * f);
    (at, heading(a, b), (travelled / (4.0 * side)) as u32)
}

/// The camera's sweep (radians, relative to the heading) `seconds` into the
/// flight: +-60 degrees over a 6 s period.
pub fn downtown_sweep(seconds: f32) -> f32 {
    (seconds * std::f32::consts::TAU / 6.0).sin() * 60f32.to_radians()
}

/// The smoothed ground after a new reading `ground` `dt` seconds after the
/// last (none: not streamed in there yet, the last height kept).
pub fn smooth_ground(smoothed: Option<f32>, ground: Option<f32>, dt: f32) -> Option<f32> {
    match (smoothed, ground) {
        (Some(h), Some(g)) => Some(h + (g - h) * (1.0 - (-dt.clamp(0.0, 1.0) / GROUND_TAU).exp())),
        (None, g) => g,
        (h, None) => h,
    }
}

/// The flight's height over smoothed ground `ground` (none yet: over the
/// reference height).
pub fn downtown_height(ground: Option<f32>) -> f32 {
    let floor = DOWNTOWN_GROUND + DOWNTOWN_UP;
    ground.map_or(floor, |g| floor.max(g + DOWNTOWN_UP))
}

/// The flight's edges in order, as the position lines name them.
pub const EDGE_NAMES: [&str; 4] = ["east", "north", "west", "south"];

/// The square's corner `k` (0 the start, then counter-clockwise; 4 is 0).
pub fn downtown_corner(k: usize) -> (f32, f32) {
    let s = DOWNTOWN_SIDE;
    let c = [(0.0, 0.0), (s, 0.0), (s, s), (0.0, s)][k % 4];
    (DOWNTOWN_CORNER.0 + c.0, DOWNTOWN_CORNER.1 + c.1)
}

/// Where along the flight it is `seconds` in at `speed`: laps done, the edge
/// (0 to 3), and metres along the lap.
pub fn downtown_progress(seconds: f32, speed: f32) -> (u32, usize, f32) {
    let lap = 4.0 * DOWNTOWN_SIDE;
    let travelled = seconds.max(0.0) * speed;
    let along = travelled % lap;
    ((travelled / lap) as u32, ((along / DOWNTOWN_SIDE) as usize).min(3), along)
}

/// A position line this often (seconds of the route): the run's frame
/// lines can then be cut by place, not only by time.
pub const POSITION_EVERY: f64 = 30.0;

/// The drive's car counts as stuck under this speed (m/s) for this long.
pub const STALL_SPEED: f32 = 1.0;
pub const STALL_S: f64 = 20.0;

/// Watches the drive's car for being stuck.
#[derive(Default, Debug)]
pub struct StallWatch {
    since: Option<f64>,
}

impl StallWatch {
    /// At `now` seconds, the car at `speed`: whether it has been stuck long
    /// enough (then the watch starts over).
    pub fn step(&mut self, now: f64, speed: f32) -> bool {
        if speed >= STALL_SPEED {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        if now - since >= STALL_S {
            self.since = None;
            return true;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// The natives and their check
// ---------------------------------------------------------------------------

/// The PE timestamp of game build 1.0.2.1 (Xbox Series), the only one the
/// offsets below are for.
pub const BUILD: u32 = 1_794_606_036;

/// A native: its id and its handler's offset in 1.0.2.1.
#[derive(Clone, Copy, Debug)]
pub struct Native {
    pub name: &'static str,
    pub id: u64,
    pub rva: usize,
}

macro_rules! natives {
    ($($konst:ident = $name:literal, $id:literal, $rva:literal;)*) => {
        $(const $konst: Native = Native { name: $name, id: $id, rva: $rva };)*
        /// Every native the routes call (offsets and ids read from the
        /// 1.0.2.1 executable: each handler's cold block writes its id).
        pub const NATIVES: &[Native] = &[$($konst),*];
    };
}

natives! {
    PLAYER_PED_ID = "PLAYER_PED_ID", 0x6471_F11F_F69D_8A77, 0x450_4480;
    GET_FRAME_COUNT = "GET_FRAME_COUNT", 0x030E_FF3E_8820_56A7, 0x3E8_5700;
    GET_ID_OF_THIS_THREAD = "GET_ID_OF_THIS_THREAD", 0x9410_969F_AAAD_A3CB, 0x446_8FF0;
    GET_ENTITY_COORDS = "GET_ENTITY_COORDS", 0x6C66_0BB2_5792_A0F9, 0x3C0_9D00;
    SET_ENTITY_COORDS = "SET_ENTITY_COORDS", 0xF9F5_FD94_F97B_C258, 0x3C1_3760;
    SET_ENTITY_COORDS_NO_OFFSET = "SET_ENTITY_COORDS_NO_OFFSET", 0x53E2_5C7A_DC65_CCAE, 0x3C1_36D0;
    SET_ENTITY_HEADING = "SET_ENTITY_HEADING", 0xBA3B_9AE4_30D4_63F9, 0x3C1_3B80;
    SET_ENTITY_INVINCIBLE = "SET_ENTITY_INVINCIBLE", 0x3BD9_0347_5A3C_78C9, 0x3C1_4370;
    SET_ENTITY_COLLISION = "SET_ENTITY_COLLISION", 0xF6BA_C473_0990_7DF6, 0x3C1_34D0;
    FREEZE_ENTITY_POSITION = "FREEZE_ENTITY_POSITION", 0x294E_68AB_8261_0485, 0x3C0_8A00;
    GET_ENTITY_MODEL = "GET_ENTITY_MODEL", 0x6DEF_2C9A_2589_560C, 0x3C0_A460;
    GET_ENTITY_SPEED = "GET_ENTITY_SPEED", 0x5ACC_207E_0494_5AEF, 0x3C0_A900;
    DOES_ENTITY_EXIST = "DOES_ENTITY_EXIST", 0xD1F0_E988_2BD4_2914, 0x3C0_7510;
    GET_GROUND_Z = "GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD", 0x9CE6_1954_D5D6_3565, 0x3E8_5910;
    SET_CAM_RELATIVE = "_0x19A22EB794602C16 (camera heading, pitch)", 0x19A2_2EB7_9460_2C16, 0x3CD_0020;
    SET_DRIVER_ABILITY = "SET_DRIVER_ABILITY", 0xFBD0_3A3C_4E6A_0057, 0x4BD_6770;
    GET_VEHICLE_PED_IS_USING = "GET_VEHICLE_PED_IS_USING", 0xE5D1_5782_9F6B_52FE, 0x4BF_5050;
    SET_PED_INTO_VEHICLE = "SET_PED_INTO_VEHICLE", 0x61E3_F9C2_08A4_F29D, 0x4BF_8EA0;
    TASK_VEHICLE_DRIVE_TO_COORD = "TASK_VEHICLE_DRIVE_TO_COORD", 0x9A62_8858_1D5D_55D0, 0x44C_9120;
    CREATE_VEHICLE = "VI_CREATE_VEHICLE_ASYNC", 0xE964_9529_58DE_F7B3, 0x4A8_0260;
    SET_CLOCK_TIME = "SET_CLOCK_TIME", 0x04D2_1127_C5AD_3A60, 0x3CD_69A0;
    PAUSE_CLOCK = "PAUSE_CLOCK", 0x6D40_C881_B2E5_A6F3, 0x3CD_53C0;
    SET_WEATHER_TYPE = "SET_WEATHER_TYPE", 0x01F6_A4A5_A6E8_B0E5, 0x3E9_20D0;
    REQUEST_COLLISION_AT_COORD = "REQUEST_COLLISION_AT_COORD", 0x9D5F_CC36_F5C8_DF0E, 0x446_9E80;
    SET_MAX_WANTED_LEVEL = "SET_MAX_WANTED_LEVEL", 0x11DC_91E6_D75B_42D3, 0x3E9_0B70;
}

/// PLAYER_PED_ID's handler's first bytes as compared (`push rsi ; push rdi ;
/// push rbx ; sub rsp, 30h | cmp dword [rcx+10h], 0 ; mov rsi, rcx`); the
/// first [`PLAYER_PED_ID_MOVED`] (whole instructions, none relative to where
/// they are) go into the trampoline.
pub const PLAYER_PED_ID_HEAD: [u8; 14] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xce];
pub const PLAYER_PED_ID_MOVED: usize = 7;

/// Spawning (1.0.2.1): the strong handle helpers `(holder, object)` and
/// `(holder)` with their first bytes (`push r15 ; push r14 ; push r12 ; push
/// rsi ; push rdi ; push rbx ; sub rsp, ..`, then the first plain moves),
/// the vehicle create task type (its record hash), the model key of the
/// Dinka Blista, and how many frames a create may take.
const PIN: usize = 0x381_A110;
const PIN_HEAD: [u8; 16] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x38, 0x48, 0x89, 0xd7];
const UNPIN: usize = 0x205_D410;
const UNPIN_HEAD: [u8; 19] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0x83, 0x39, 0x00, 0x48, 0x89, 0xce];
const VEHICLE_TASK: u64 = 0xB160_382E_3F59_FF92;
const BLISTA: u64 = plan::BLISTA;
const SPAWN_FRAMES: u32 = 300;

/// Functions compared by their first bytes: name, offset, bytes.
pub const HEADS: [(&str, usize, &[u8]); 3] = [
    ("PLAYER_PED_ID's handler", 0x450_4480, &PLAYER_PED_ID_HEAD),
    ("the strong handle helper", PIN, &PIN_HEAD),
    ("the strong handle release", UNPIN, &UNPIN_HEAD),
];

/// Reads `len` bytes of the image at offset `rva`, `None` where it cannot.
pub type Reader<'a> = &'a dyn Fn(usize, usize) -> Option<Vec<u8>>;

/// The id the handler at `rva` writes in its cold block, if it has the
/// usual shape.
pub fn handler_id(read: Reader<'_>, rva: usize) -> Option<u64> {
    let code = read(rva, 0x50)?;
    let o = code.windows(4).position(|w| w == [0x83, 0x79, 0x10, 0x00])?;
    let mut cold = None;
    for k in o + 4..(o + 16).min(code.len() - 6) {
        if code[k] == 0x78 {
            cold = Some(rva as i64 + k as i64 + 2 + i64::from(code[k + 1] as i8));
            break;
        }
        if code[k] == 0x0f && code[k + 1] == 0x88 {
            let rel = i32::from_le_bytes([code[k + 2], code[k + 3], code[k + 4], code[k + 5]]);
            cold = Some(rva as i64 + k as i64 + 6 + i64::from(rel));
            break;
        }
    }
    let block = read(usize::try_from(cold?).ok()?, 24)?;
    (0..14).find(|&k| matches!(block[k], 0x48 | 0x49) && (0xb8..=0xbf).contains(&block[k + 1])).map(|k| {
        let mut id = [0u8; 8];
        id.copy_from_slice(&block[k + 2..k + 10]);
        u64::from_le_bytes(id)
    })
}

/// Checks every native's handler and every compared head: `Err` names the
/// first that differs and its offset.
pub fn check(read: Reader<'_>, natives: &[Native], heads: &[(&str, usize, &[u8])]) -> Result<(), String> {
    for n in natives {
        match handler_id(read, n.rva) {
            Some(id) if id == n.id => {}
            Some(id) => {
                return Err(format!(
                    "{} at title+{:#x} writes id {id:#018x}, not {:#018x}: not where 1.0.2.1 has it",
                    n.name, n.rva, n.id
                ));
            }
            None => return Err(format!("{} at title+{:#x} is not a native handler of the shape expected", n.name, n.rva)),
        }
    }
    for (name, at, bytes) in heads {
        if read(*at, bytes.len()).is_none_or(|b| b != *bytes) {
            return Err(format!("{name} at title+{at:#x} does not begin with the bytes expected (another build, or hooked already?)"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// When the route starts
// ---------------------------------------------------------------------------

/// What the start's watch says this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm {
    /// The world or the player is not in yet.
    Wait,
    /// Both just became so: the count starts.
    Armed,
    /// One of them went again: the count starts over when they are back.
    Broken,
    /// Counted out: start.
    Go,
}

/// The start's watch: the world in and the player in it, for `after`
/// seconds without a break.
#[derive(Default, Debug)]
pub struct Arming {
    since: Option<f64>,
}

impl Arming {
    /// At `now` seconds: whether the route starts.
    pub fn step(&mut self, now: f64, world_in: bool, player: bool, after: f64) -> Arm {
        match (self.since, world_in && player) {
            (None, false) => Arm::Wait,
            (None, true) => {
                self.since = Some(now);
                if after <= 0.0 { Arm::Go } else { Arm::Armed }
            }
            (Some(_), false) => {
                self.since = None;
                Arm::Broken
            }
            (Some(t), true) if now - t >= after => Arm::Go,
            (Some(_), true) => Arm::Wait,
        }
    }
}

/// The script thread election (frames), as ViceHook's.
const ELECT_FRAMES: i64 = 60;
const LOST_FRAMES: i64 = 90;

/// The game script thread the route steps in: the one that calls on the
/// most of [`ELECT_FRAMES`] frames, elected again when it has not called for
/// [`LOST_FRAMES`].
#[derive(Default, Debug)]
pub struct Election {
    /// The elected thread, and the frame it was last seen.
    chosen: Option<(i64, i64)>,
    /// The election under way: its first frame; per thread the frames it
    /// called on, and the last.
    running: Option<(i64, Vec<(i64, i64, i64)>)>,
}

impl Election {
    /// Whether `thread`, calling at `frame`, is the one to step in.
    pub fn elected(&mut self, frame: i64, thread: i64) -> bool {
        if let Some((id, seen)) = self.chosen {
            if thread == id {
                self.chosen = Some((id, frame));
                return true;
            }
            if frame - seen < LOST_FRAMES {
                return false;
            }
            tracing::info!(thread = id, "bench route: the game script thread stopped calling; electing another");
            self.chosen = None;
        }
        let (start, seen) = self.running.get_or_insert_with(|| (frame, Vec::new()));
        match seen.iter_mut().find(|s| s.0 == thread) {
            Some(s) if s.2 != frame => {
                s.1 += 1;
                s.2 = frame;
            }
            Some(_) => {}
            None => seen.push((thread, 1, frame)),
        }
        if frame - *start < ELECT_FRAMES {
            return false;
        }
        let best = seen.iter().max_by(|x, y| x.1.cmp(&y.1).then(y.0.cmp(&x.0))).map(|s| (s.0, s.1));
        let (span, threads) = (frame - *start, seen.len());
        self.running = None;
        let Some((id, frames)) = best else {
            return false;
        };
        self.chosen = Some((id, frame));
        tracing::info!(thread = id, frames, of = span, threads, "bench route: steps in this game script thread");
        id == thread
    }
}

/// A Windows `FILETIME` (100 ns since 1601) as seconds since 1970.
pub fn filetime_unix_seconds(t: u64) -> f64 {
    t as f64 / 1e7 - 11_644_473_600.0
}

// ---------------------------------------------------------------------------
// The guard
// ---------------------------------------------------------------------------

static FAULT_AT: AtomicUsize = AtomicUsize::new(0);

// `victory_bench_guard(f, a, b, out)` calls `f(a, b)`, stores its rax in
// `*out` and returns 0; an exception in `f` that nothing below handles
// reaches `victory_bench_except`, which unwinds to the landing with the
// exception code in eax (what `__try`/`__except` does in C). (The loader has
// no guarded call of its own: the crash handlers only report, and the
// layer's guarded copies are `rep movsb` sites a vectored handler knows.)
std::arch::global_asm!(
    ".globl victory_bench_guard",
    ".globl victory_bench_landing",
    ".def victory_bench_guard",
    ".scl 2",
    ".type 32",
    ".endef",
    ".seh_proc victory_bench_guard",
    "victory_bench_guard:",
    "push rbx",
    ".seh_pushreg rbx",
    "sub rsp, 32",
    ".seh_stackalloc 32",
    ".seh_endprologue",
    ".seh_handler victory_bench_except, @except",
    "mov rbx, r9",
    "mov rax, rcx",
    "mov rcx, rdx",
    "mov rdx, r8",
    "call rax",
    "mov qword ptr [rbx], rax",
    "xor eax, eax",
    "victory_bench_landing:",
    "add rsp, 32",
    "pop rbx",
    "ret",
    ".seh_endproc",
);

unsafe extern "system" {
    fn victory_bench_guard(f: usize, a: usize, b: usize, out: *mut u64) -> u32;
    fn victory_bench_landing();
}

/// The guard's exception handler (an x64 language handler).
#[unsafe(no_mangle)]
unsafe extern "system" fn victory_bench_except(
    record: *mut EXCEPTION_RECORD,
    frame: *mut core::ffi::c_void,
    context: *mut CONTEXT,
    _dispatcher: *mut core::ffi::c_void,
) -> i32 {
    // EXCEPTION_UNWINDING | EXCEPTION_EXIT_UNWIND | EXCEPTION_TARGET_UNWIND |
    // EXCEPTION_COLLIDED_UNWIND: an unwind passing through, not ours to take.
    const UNWIND: u32 = 0x66;
    // SAFETY: the system passes the exception being dispatched.
    let (flags, code, at) = unsafe { ((*record).ExceptionFlags, (*record).ExceptionCode as u32, (*record).ExceptionAddress as usize) };
    if flags & UNWIND != 0 {
        return 1; // ExceptionContinueSearch
    }
    FAULT_AT.store(at, Ordering::Relaxed);
    // SAFETY: unwinds to the guard's own frame (`frame` is its establisher
    // frame) and resumes at its landing with the code as its result, as
    // `__C_specific_handler` does for `__except`. Does not return.
    unsafe {
        RtlUnwindEx(
            frame,
            victory_bench_landing as *const core::ffi::c_void,
            record,
            code as usize as *const core::ffi::c_void,
            context,
            std::ptr::null(),
        );
    }
    1
}

/// A fault in a guarded call: the exception code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault(pub u32);

/// Calls `f(a, b)` under the guard.
///
/// # Safety
/// `f` is a function taking two integer arguments, callable here.
pub unsafe fn guarded(f: usize, a: usize, b: usize) -> Result<u64, Fault> {
    let mut out = 0u64;
    // SAFETY: forwarded from the caller; `out` lives across the call.
    match unsafe { victory_bench_guard(f, a, b, &mut out) } {
        0 => Ok(out),
        code => Err(Fault(code)),
    }
}

// ---------------------------------------------------------------------------
// Calling natives
// ---------------------------------------------------------------------------

static BASE: AtomicUsize = AtomicUsize::new(0);
static IMAGE_SIZE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static TICKING: AtomicBool = AtomicBool::new(false);
/// The route ended (stopped after a fault): the hook only passes calls on.
static DONE: AtomicBool = AtomicBool::new(false);
static LAST_FRAME: AtomicI64 = AtomicI64::new(-1);
static STATE: Mutex<Option<Driver>> = Mutex::new(None);
static ROUTE_NAME: OnceLock<&'static str> = OnceLock::new();
/// Whether the world is in (the play clock), from the runtime.
static WORLD_IN: OnceLock<fn() -> bool> = OnceLock::new();
/// The route read from a file (`file:<path>`).
static PLAN: OnceLock<Plan> = OnceLock::new();

fn route_name() -> &'static str {
    ROUTE_NAME.get().copied().unwrap_or("?")
}

/// An address as `title+offset` where it is in the image.
fn where_(at: usize) -> String {
    let base = BASE.load(Ordering::Relaxed);
    match at.checked_sub(base) {
        Some(o) if o < IMAGE_SIZE.load(Ordering::Relaxed) => format!("title+{o:#x}"),
        _ => format!("{at:#x}"),
    }
}

/// What a native handler is given.
#[repr(C)]
struct NativeContext {
    args: *mut u64,
    ret: *mut u64,
    argc: i32,
    retc: i32,
}

/// Why a route stops.
#[derive(Debug)]
enum RouteError {
    Fault(&'static str, Fault),
    Failed(String),
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteError::Fault(name, Fault(code)) => {
                write!(f, "{name} faulted (exception {code:#010x} at {})", where_(FAULT_AT.load(Ordering::Relaxed)))
            }
            RouteError::Failed(why) => f.write_str(why),
        }
    }
}

type Step<T> = Result<T, RouteError>;

/// Calls a native: `args` its cells; the first result cells back.
fn call(n: Native, args: &[u64]) -> Step<[u64; 4]> {
    let handler = if n.id == PLAYER_PED_ID.id { TRAMPOLINE.load(Ordering::Relaxed) } else { BASE.load(Ordering::Relaxed) + n.rva };
    let mut cells = [0u64; 32];
    cells[..args.len()].copy_from_slice(args);
    let mut ret = [0u64; 16];
    let mut ctx = NativeContext { args: cells.as_mut_ptr(), ret: ret.as_mut_ptr(), argc: args.len() as i32, retc: 4 };
    // SAFETY: a handler checked at the start to be this native's (or the
    // trampoline of PLAYER_PED_ID's); the context and its cells live across
    // the call.
    unsafe { guarded(handler, &mut ctx as *mut NativeContext as usize, 0) }.map_err(|f| RouteError::Fault(n.name, f))?;
    Ok([ret[0], ret[1], ret[2], ret[3]])
}

/// A script entity reference (two cells); all zero is none.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Entity([u64; 2]);

impl Entity {
    fn valid(self) -> bool {
        self.0 != [0, 0]
    }
}

fn f(v: f32) -> u64 {
    u64::from(v.to_bits())
}

fn int(v: i32) -> u64 {
    u64::from(v as u32)
}

fn flag(v: bool) -> u64 {
    u64::from(v)
}

/// A vector: x and y in the first cell, z in the second.
fn vector(x: f32, y: f32, z: f32) -> [u64; 2] {
    [f(x) | f(y) << 32, f(z)]
}

/// The game's one-at-a-time hash of a name, lower case.
const fn joaat(name: &[u8]) -> u32 {
    let mut h = 0u32;
    let mut i = 0;
    while i < name.len() {
        h = h.wrapping_add(name[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

fn player() -> Step<Entity> {
    let r = call(PLAYER_PED_ID, &[])?;
    Ok(Entity([r[0], r[1]]))
}

fn coords(e: Entity) -> Step<(f32, f32, f32)> {
    let r = call(GET_ENTITY_COORDS, &[e.0[0], e.0[1], 0])?;
    Ok((f32::from_bits(r[0] as u32), f32::from_bits((r[0] >> 32) as u32), f32::from_bits(r[1] as u32)))
}

/// The ground's height under (x, y), once it has streamed in.
fn ground_z(x: f32, y: f32) -> Step<Option<f32>> {
    let mut z = 0f32;
    let mut normal = [0f32; 4];
    let v = vector(x, y, 1000.0);
    // The native writes through plain pointers (float*, vector*).
    let r = call(GET_GROUND_Z, &[v[0], v[1], &mut z as *mut f32 as u64, normal.as_mut_ptr() as u64])?;
    Ok((r[0] & 0xff != 0).then_some(z))
}

fn set_invincible(e: Entity) -> Step<()> {
    call(SET_ENTITY_INVINCIBLE, &[e.0[0], e.0[1], flag(true)]).map(drop)
}

fn freeze(e: Entity, on: bool) -> Step<()> {
    call(FREEZE_ENTITY_POSITION, &[e.0[0], e.0[1], flag(on)]).map(drop)
}

fn teleport(e: Entity, x: f32, y: f32, z: f32) -> Step<()> {
    let v = vector(x, y, z);
    call(SET_ENTITY_COORDS, &[e.0[0], e.0[1], v[0], v[1], 0, 0, 0, 0, f(-1.0)]).map(drop)
}

fn vehicle_of(ped: Entity) -> Step<Entity> {
    let r = call(GET_VEHICLE_PED_IS_USING, &[ped.0[0], ped.0[1], 0])?;
    Ok(Entity([r[0], r[1]]))
}

fn seat(ped: Entity, vehicle: Entity) -> Step<()> {
    call(SET_PED_INTO_VEHICLE, &[ped.0[0], ped.0[1], vehicle.0[0], vehicle.0[1], int(-1)]).map(drop)
}

fn speed_of(e: Entity) -> Step<f32> {
    Ok(f32::from_bits(call(GET_ENTITY_SPEED, &[e.0[0], e.0[1]])?[0] as u32))
}

/// An entity's model as GET_ENTITY_MODEL gives it (the whole first cell).
fn model_value(e: Entity) -> Step<u64> {
    Ok(call(GET_ENTITY_MODEL, &[e.0[0], e.0[1]])?[0])
}

/// A made vehicle's model, for the driving task (its low 32 bits, as the
/// fork passes it); one line compares the whole value with the key it was
/// made from (whether a recorded model value can be made again).
fn made_model(name: &str, car: Entity, key: u64) -> Step<u32> {
    let value = model_value(car)?;
    tracing::info!(
        "bench route {name}: the vehicle made from model key {key:#018x}; GET_ENTITY_MODEL gives {value:#018x} ({})",
        if value == key { "the same: a recorded model value can be made again" } else { "not the key" }
    );
    Ok(value as u32)
}

/// The route's hour, the clock stopped, the weather `weather` (a name's
/// hash) held and no wanted level, for the same light and no chase on every
/// run.
fn fix_time_and_weather(hour: i32, minute: i32, weather: u32) -> Step<()> {
    call(SET_CLOCK_TIME, &[int(hour), int(minute), int(0), flag(false)])?;
    call(PAUSE_CLOCK, &[flag(true), flag(false)])?;
    // Instant, and held until CLEAR_WEATHER_TYPE_PERSIST.
    call(SET_WEATHER_TYPE, &[u64::from(weather), flag(true), flag(true), flag(false), f(0.0), flag(false), flag(false)])?;
    call(SET_MAX_WANTED_LEVEL, &[int(0)])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading the game's memory (for the spawn)
// ---------------------------------------------------------------------------

/// Whether `len` bytes at `at` are committed, readable memory.
fn readable(at: u64, len: usize) -> bool {
    if at < 0x10000 || at.checked_add(len as u64).is_none() {
        return false;
    }
    let mut page = at & !0xfff;
    while page < at + len as u64 {
        // SAFETY: a plain struct, all zero is valid.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query about an address; `info` is ours.
        let got = unsafe { VirtualQuery(page as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if got == 0 || info.State != MEM_COMMIT || info.Protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 || info.Protect & 0xee == 0 {
            return false;
        }
        page += 0x1000;
    }
    true
}

/// A value of the game's memory, if readable.
fn read<T: Copy>(at: u64) -> Option<T> {
    // SAFETY: committed and readable (checked just before).
    readable(at, size_of::<T>()).then(|| unsafe { (at as *const T).read_unaligned() })
}

fn read_bytes(at: u64, out: &mut [u8]) -> bool {
    if !readable(at, out.len()) {
        return false;
    }
    // SAFETY: committed and readable (checked just before).
    unsafe { std::ptr::copy_nonoverlapping(at as *const u8, out.as_mut_ptr(), out.len()) };
    true
}

/// The slot of the TLS array that holds the game's per-thread block, once
/// found (-1 before).
static TLS_SLOT: AtomicI64 = AtomicI64::new(-1);

fn tls_array() -> u64 {
    let array: u64;
    // SAFETY: reads this thread's TLS array pointer from its TEB.
    unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags)) };
    array
}

/// The game's TLS block of this thread: the image's own slot (the loader
/// redirects the title's TLS loads to it), or else the slot whose block holds
/// at +0x1478 a script context with its vtable in the image (and one at
/// +0x1470), as ViceHook finds it.
fn game_block() -> Option<u64> {
    let array = tls_array();
    let slot = TLS_SLOT.load(Ordering::Relaxed);
    if slot >= 0 {
        return read::<u64>(array + slot as u64 * 8).filter(|b| *b != 0);
    }
    let base = BASE.load(Ordering::Relaxed) as u64;
    let size = IMAGE_SIZE.load(Ordering::Relaxed) as u64;
    let ours = u64::from(crate::image_tls_index());
    for slot in std::iter::once(ours).chain((0..64u64).filter(|s| *s != ours)) {
        let Some(block) = read::<u64>(array + slot * 8).filter(|b| *b != 0) else {
            continue;
        };
        let vtable = read::<u64>(block + 0x1478).filter(|c| *c != 0).and_then(read::<u64>);
        let other = read::<u64>(block + 0x1470).filter(|c| *c != 0);
        if vtable.is_some_and(|v| v >= base && v < base + size) && other.is_some() {
            TLS_SLOT.store(slot as i64, Ordering::Relaxed);
            tracing::info!(slot, image_slot = ours, "bench route: the game's TLS block found");
            return Some(block);
        }
    }
    None
}

/// The calling script program: `[block + 0x1478]->vtbl[4]()`.
fn current_program() -> Step<u64> {
    let fail = || RouteError::Failed("no script program on this thread".into());
    let block = game_block().ok_or_else(fail)?;
    let context = read::<u64>(block + 0x1478).filter(|c| *c != 0).ok_or_else(fail)?;
    let get = read::<u64>(context).and_then(|vt| read::<u64>(vt + 4 * 8)).ok_or_else(fail)?;
    let size = IMAGE_SIZE.load(Ordering::Relaxed) as u64;
    if get.checked_sub(BASE.load(Ordering::Relaxed) as u64).is_none_or(|o| o >= size) {
        return Err(fail());
    }
    // SAFETY: the context's own method (in the image), called with it, as
    // the game's task builder does.
    unsafe { guarded(get as usize, context as usize, 0) }.map_err(|f| RouteError::Fault("the script context", f))
}

/// The calling program's token for a task type: its type ranges are 24-byte
/// entries {module, ?, first token, end} at program +0x148 (count at
/// +0x144); a module's 136-byte type records are at [module + 0x30], the
/// type's hash at +0x10 of each.
fn token_for(type_hash: u64) -> Step<u32> {
    let program = current_program()?;
    let none = || RouteError::Failed("no vehicle task type in this script program".into());
    let table = read::<u64>(program + 0x148).ok_or_else(none)?;
    let count = read::<u32>(program + 0x144).ok_or_else(none)?;
    let mut records = vec![0u8; 136 * 4096];
    for i in 0..count.min(64) {
        let entry = table + u64::from(i) * 24;
        let (Some(module), Some(first), Some(end)) = (read::<u64>(entry), read::<u32>(entry + 16), read::<u32>(entry + 20)) else {
            continue;
        };
        let Some(recs) = read::<u64>(module + 0x30) else {
            continue;
        };
        let mut at = first;
        while at < end {
            let n = (end - at).min(4096);
            let buf = &mut records[..n as usize * 136];
            if !read_bytes(recs + u64::from(at - first) * 136, buf) {
                break;
            }
            if let Some(k) = buf.chunks_exact(136).position(|r| r[0x10..0x18] == type_hash.to_le_bytes()) {
                return Ok(at + k as u32);
            }
            at += n;
        }
    }
    Err(none())
}

/// Where a strong handle points now (the GC moves objects): [block +
/// 0x1470] -> [+0x1610] + slot * [+0x161C], each slot `object | 1 << 56`.
fn resolve_strong(handle: u32) -> Option<u64> {
    let context = read::<u64>(game_block()? + 0x1470)?;
    let slots = read::<u64>(context + 0x1610)?;
    let stride = read::<u32>(context + 0x161c)?;
    let v = read::<u64>(slots + u64::from((handle >> 4) & 0xff_ffff) * u64::from(stride))?;
    Some(v & 0x00ff_ffff_ffff_ffff)
}

/// A vehicle being made: the create task, held strongly.
struct Spawning {
    holder: Box<[u64; 4]>,
    frames: u32,
}

/// Starts making a Blista at (x, y, z) facing `heading`.
fn spawn_blista(x: f32, y: f32, z: f32, heading: f32) -> Step<Spawning> {
    spawn_model(BLISTA, x, y, z, heading)
}

/// Starts making the vehicle of model key `model` at (x, y, z) facing
/// `heading`.
fn spawn_model(model: u64, x: f32, y: f32, z: f32, heading: f32) -> Step<Spawning> {
    let token = token_for(VEHICLE_TASK)?;
    // The 96-byte block as the game's own calls fill it: model at +0x00, no
    // setup (-1) at +0x1C, position at +0x20, heading at +0x30, flags
    // 0x10100 at +0x38, -1.0f at +0x54; then the cancel token (0) and the
    // type token.
    let p = vector(x, y, z);
    let mut cells = [0u64; 14];
    cells[0] = model;
    cells[3] = 0xffff_ffff << 32;
    cells[4] = p[0];
    cells[5] = p[1];
    cells[6] = f(heading);
    cells[7] = 0x10100;
    cells[10] = 0xbf80_0000_0000_0000;
    cells[13] = u64::from(token);
    let task = call(CREATE_VEHICLE, &cells)?[0];
    if !readable(task, 0x40) {
        return Err(RouteError::Failed("the vehicle create native gave no task".into()));
    }
    let mut holder = Box::new([0u64; 4]);
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: the game's strong-handle helper (its head compared at the
    // start), with a holder of ours and the task the create native returned.
    unsafe { guarded(base + PIN, holder.as_mut_ptr() as usize, task as usize) }.map_err(|f| RouteError::Fault("holding the create task", f))?;
    if holder[0] as u32 == 0 {
        return Err(RouteError::Failed("the vehicle create task could not be held".into()));
    }
    Ok(Spawning { holder, frames: 0 })
}

impl Spawning {
    /// The vehicle, once made. Task layout: status byte +0x12 (5 done),
    /// +0x20 error (0 when none), +0x28 the entity reference.
    fn poll(&mut self) -> Step<Option<Entity>> {
        self.frames += 1;
        let mut q = [0u64; 8];
        let done = resolve_strong(self.holder[0] as u32).is_some_and(|at| {
            // SAFETY: plain bytes; the array is ours.
            let bytes = unsafe { std::slice::from_raw_parts_mut(q.as_mut_ptr().cast::<u8>(), 64) };
            read_bytes(at, bytes) && (q[2] >> 16) & 0xff == 5
        });
        if !done {
            if self.frames > SPAWN_FRAMES {
                // A task still running stays held (a small leak): releasing
                // a running task corrupts the heap.
                return Err(RouteError::Failed(format!("the vehicle was not made in {SPAWN_FRAMES} frames")));
            }
            return Ok(None);
        }
        let base = BASE.load(Ordering::Relaxed);
        // SAFETY: the game's release helper (its head compared at the
        // start), with our holder; only once the task is done (an early
        // release corrupted the heap).
        unsafe { guarded(base + UNPIN, self.holder.as_mut_ptr() as usize, 0) }.map_err(|f| RouteError::Fault("releasing the create task", f))?;
        if q[4] != 0 {
            return Err(RouteError::Failed("the game refused the vehicle".into()));
        }
        let vehicle = Entity([q[5], q[6]]);
        if !vehicle.valid() {
            return Err(RouteError::Failed("the vehicle create gave none".into()));
        }
        Ok(Some(vehicle))
    }
}

// ---------------------------------------------------------------------------
// The routes
// ---------------------------------------------------------------------------

/// How high the player is held over a route's start while its ground streams
/// in (from 800 m up the drive's collision never loaded).
const HOLD_Z: f32 = 300.0;
/// The drive: a waypoint is reached within this many metres; a leg not done
/// in [`LEG_LIMIT`] is skipped.
const REACHED_M: f32 = 40.0;
const LEG_LIMIT: Duration = Duration::from_secs(180);
/// The drive's AI cruise speed (m/s, as the fork's).
const DRIVE_CRUISE: f32 = 30.0;
/// The driving style the drive's AI task is given (the fork's).
const DRIVING_STYLE: i32 = 1_074_528_293;
/// The longest a route's start waits for its ground to stream in.
const GROUND_WAIT: Duration = Duration::from_secs(60);
/// After this long waiting for the world, one line says what is missing.
const WAIT_SAY: Duration = Duration::from_secs(300);

/// Where a route starts: the flight's corner, the drive's first waypoint.
pub fn start_point(route: Route) -> (f32, f32) {
    if route.flies() { DOWNTOWN_CORNER } else { DRIVE_WAYPOINTS[0] }
}

/// The heading a route's car is made with: along its first edge or leg.
pub fn start_heading(route: Route) -> f32 {
    if route.flies() { downtown_at(0.0, DOWNTOWN_SPEED).1 } else { heading(DRIVE_WAYPOINTS[0], DRIVE_WAYPOINTS[1]) }
}

enum Phase {
    /// Until the world is in, the player in it, and the count done.
    Wait,
    /// The route's first steps.
    Setup,
    /// The player held over the route's start until its ground loads.
    Ground(Instant),
    /// The Blista being made at the start (at the ground height given).
    Spawn(Spawning, f32),
    Fly(Flight),
    Drive(Drive),
    /// A file's route: held over its first point until the ground loads
    /// (the vehicle the player sits in, for `vehicle current`).
    FileGround(Instant, Option<Entity>),
    /// A file's route: its vehicle being made at the first point (at the
    /// height given).
    FileSpawn(Spawning, f32),
    /// A file's flight along its points.
    Path(PathRun),
    /// The recorder.
    Record(Recorder),
    Stopped,
}

struct Flight {
    route: Route,
    mover: Entity,
    /// The car's model, when the mover is the car (for the driving task).
    model: Option<u32>,
    /// Whether the player is given a driving task along each edge.
    task: bool,
    /// The edge the task was given for.
    tasked_edge: Option<usize>,
    start: Instant,
    last: Instant,
    speed: f32,
    /// The smoothed ground height (none until first found).
    ground: Option<f32>,
    laps: u32,
    /// Seconds of the route at which the next position line is said.
    next_position: f64,
}

struct Drive {
    /// The route's name, as the lines say it.
    name: &'static str,
    car: Entity,
    model: u32,
    /// The ground height at the start, for the height of the points that
    /// have none.
    ground: f32,
    /// The points driven to, in order.
    points: Vec<Point>,
    /// Around again from the last point to the first (else one way).
    looped: bool,
    at_end: AtEnd,
    /// The AI's cruise speed (m/s) and how near a point counts as reached.
    cruise: f32,
    reach: f32,
    /// A line for every leg (the built-in drive), or only for skipped ones.
    every_leg: bool,
    /// A one-way route at its end (and staying there).
    finished: bool,
    restarts: u32,
    /// The waypoint driven to.
    goal: usize,
    legs: u32,
    tasked: bool,
    start: Instant,
    leg_start: Instant,
    lap_start: Instant,
    reseats: u32,
    last_reseat: Option<Instant>,
    stall: StallWatch,
    unsticks: u32,
    /// Metres driven (frame to frame, jumps of the car left out).
    driven: f32,
    last_at: Option<(f32, f32)>,
    next_position: f64,
}

struct Driver {
    route: Route,
    phase: Phase,
    election: Election,
    arming: Arming,
    /// Whether the world must be in by the play clock (scripted input runs).
    wait_for_play: bool,
    after: f64,
    speed: f32,
    /// The weather held: its name and hash.
    weather: (String, u32),
    /// Whether a flight in a car gives the player a driving task.
    task: bool,
    /// The recorder's file and its path (taken when the recording starts).
    record: Option<(std::fs::File, String)>,
    hooked_at: Instant,
    said_waiting: bool,
    /// The game frame of this step.
    frame: i64,
}

/// The one line said when the route starts.
fn say_started(route: Route, frame: i64) {
    tracing::info!("bench route {}: started at {:.1} s, frame {frame}", route.name(), process_seconds());
}

impl Driver {
    fn step(&mut self) -> Step<()> {
        let name = self.route.name();
        let phase = std::mem::replace(&mut self.phase, Phase::Stopped);
        self.phase = match phase {
            Phase::Wait => {
                let world = !self.wait_for_play || WORLD_IN.get().is_some_and(|f| f());
                let me = world && player()?.valid();
                let now = self.hooked_at.elapsed();
                match self.arming.step(now.as_secs_f64(), world, me, self.after) {
                    Arm::Go if self.route == Route::Record => {
                        let (file, path) = self.record.take().ok_or_else(|| RouteError::Failed("the recorder's file is gone".into()))?;
                        tracing::info!(
                            "bench route record: the world is in and the player in it; recording to {path}, a line every {:.0} s",
                            RECORD_EVERY.as_secs_f32()
                        );
                        Phase::Record(Recorder::new(file, path))
                    }
                    Arm::Go => Phase::Setup,
                    Arm::Armed => {
                        tracing::info!(
                            "bench route {name}: the world is in and the player in it; the route starts in {:.0} s (VICTORY_BENCH_ROUTE_AFTER_S)",
                            self.after
                        );
                        Phase::Wait
                    }
                    Arm::Broken => {
                        tracing::info!("bench route {name}: the world or the player went (loading?); waiting again");
                        Phase::Wait
                    }
                    Arm::Wait => {
                        if !self.said_waiting && now > WAIT_SAY {
                            self.said_waiting = true;
                            let missing = if world { "the player ped (PLAYER_PED_ID gives none)" } else { "the play clock (input: the play clock starts)" };
                            tracing::warn!("bench route {name}: still waiting after {} s for {missing}", WAIT_SAY.as_secs());
                        }
                        Phase::Wait
                    }
                }
            }
            Phase::Setup if self.route == Route::File => self.setup_file()?,
            Phase::Setup => self.setup()?,
            Phase::Ground(since) => {
                let (x, y) = start_point(self.route);
                let v = vector(x, y, HOLD_Z - 200.0);
                call(REQUEST_COLLISION_AT_COORD, &[v[0], v[1]])?;
                match ground_z(x, y)? {
                    Some(z) => {
                        // The player beside the start, the car on it.
                        let me = player()?;
                        teleport(me, x + 3.0, y, z + 1.0)?;
                        freeze(me, false)?;
                        match spawn_blista(x, y, z + 0.5, start_heading(self.route)) {
                            Ok(spawning) => Phase::Spawn(spawning, z),
                            Err(e @ RouteError::Failed(_)) if self.route.flies() => {
                                tracing::warn!("bench route {name}: no car ({e}); flying the player on foot");
                                Phase::Fly(self.start_flight(me, None)?)
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    None if since.elapsed() > GROUND_WAIT => {
                        return Err(RouteError::Failed(format!(
                            "the ground at the start ({x:.0}, {y:.0}) did not load in {} s",
                            GROUND_WAIT.as_secs()
                        )));
                    }
                    None => Phase::Ground(since),
                }
            }
            Phase::Spawn(mut spawning, ground) => {
                let me = player()?;
                match spawning.poll() {
                    Ok(None) => Phase::Spawn(spawning, ground),
                    Ok(Some(car)) => {
                        seat(me, car)?;
                        let model = made_model(name, car, BLISTA)?;
                        if self.route.flies() {
                            Phase::Fly(self.start_flight(car, Some(model))?)
                        } else {
                            let points = DRIVE_WAYPOINTS.iter().map(|&(x, y)| Point { x, y, z: None }).collect();
                            Phase::Drive(self.start_drive(car, model, ground, points, true, AtEnd::Stay, DRIVE_CRUISE, REACHED_M, true)?)
                        }
                    }
                    Err(e @ RouteError::Failed(_)) if self.route.flies() => {
                        tracing::warn!("bench route {name}: no car ({e}); flying the player on foot");
                        Phase::Fly(self.start_flight(me, None)?)
                    }
                    Err(e) => return Err(e),
                }
            }
            Phase::Fly(mut flight) => {
                flight.step(self.frame)?;
                Phase::Fly(flight)
            }
            Phase::Drive(mut drive) => {
                drive.step(self.frame)?;
                Phase::Drive(drive)
            }
            Phase::FileGround(since, car) => self.file_ground(since, car)?,
            Phase::FileSpawn(mut spawning, z) => {
                let plan = the_plan();
                let me = player()?;
                match spawning.poll() {
                    Ok(None) => Phase::FileSpawn(spawning, z),
                    Ok(Some(car)) => {
                        seat(me, car)?;
                        let key = match plan.vehicle {
                            Vehicle::Key(k) => k,
                            _ => BLISTA,
                        };
                        let model = made_model(name, car, key)?;
                        self.start_file_route(car, Some(model), z)?
                    }
                    Err(e @ RouteError::Failed(_)) if plan.mode == Mode::Flight => {
                        tracing::warn!("bench route {name}: no vehicle ({e}); flying the player on foot");
                        self.start_file_route(me, None, z)?
                    }
                    Err(e) => return Err(e),
                }
            }
            Phase::Path(mut run) => {
                run.step(self.frame)?;
                Phase::Path(run)
            }
            Phase::Record(mut recorder) => {
                recorder.step()?;
                Phase::Record(recorder)
            }
            Phase::Stopped => Phase::Stopped,
        };
        Ok(())
    }

    /// The drive's start: `car` (of `model`) driven by the game's AI through
    /// `points` (their height, where they have none, `ground`).
    #[allow(clippy::too_many_arguments)]
    fn start_drive(
        &self,
        car: Entity,
        model: u32,
        ground: f32,
        points: Vec<Point>,
        looped: bool,
        at_end: AtEnd,
        cruise: f32,
        reach: f32,
        every_leg: bool,
    ) -> Step<Drive> {
        set_invincible(car)?;
        say_started(self.route, self.frame);
        let now = Instant::now();
        Ok(Drive {
            name: self.route.name(),
            car,
            model,
            ground,
            points,
            looped,
            at_end,
            cruise,
            reach,
            every_leg,
            finished: false,
            restarts: 0,
            goal: 1,
            legs: 0,
            tasked: false,
            start: now,
            leg_start: now,
            lap_start: now,
            reseats: 0,
            last_reseat: Some(now),
            stall: StallWatch::default(),
            unsticks: 0,
            driven: 0.0,
            last_at: None,
            next_position: POSITION_EVERY,
        })
    }

    /// A file's route: time, weather and wanted level; the player (and the
    /// vehicle the player sits in, for `vehicle current`) held over its
    /// first point until the ground loads.
    fn setup_file(&mut self) -> Step<Phase> {
        let name = self.route.name();
        let plan = the_plan();
        fix_time_and_weather(plan.hour, plan.minute, self.weather.1)?;
        let me = player()?;
        set_invincible(me)?;
        let p = plan.points[0];
        let vehicle = match plan.vehicle {
            Vehicle::Current => "the vehicle the player sits in".to_owned(),
            Vehicle::None => "the player on foot".to_owned(),
            Vehicle::Key(BLISTA) => "a Blista".to_owned(),
            Vehicle::Key(k) => format!("a vehicle of model key {k:#018x}"),
        };
        let how = match plan.mode {
            Mode::Flight => format!(
                "flown at {:.0} m/s, {:.0} m over the points{}",
                plan.speed,
                plan.height,
                if plan.sweep { ", the camera sweeping" } else { "" }
            ),
            Mode::Drive | Mode::Boat => format!("driven by the game's AI at up to {:.0} m/s", plan.speed),
        };
        tracing::info!(
            "bench route {name}: setting up: {:02}:{:02} (clock paused), weather {} (held), no wanted level; the player held over              the first point ({:.0}, {:.0}) until the ground loads; {vehicle} {how} along {} points, {:.0} m, {}",
            plan.hour,
            plan.minute,
            self.weather.0,
            p.x,
            p.y,
            plan.points.len(),
            plan.length(),
            if plan.looped {
                "around again"
            } else if plan.at_end == AtEnd::Restart {
                "one way, then again from the first point"
            } else {
                "one way, then staying there"
            }
        );
        let car = match plan.vehicle {
            Vehicle::Current => {
                let car = vehicle_of(me)?;
                if !car.valid() {
                    return Err(RouteError::Failed(
                        "the route asks for the vehicle the player sits in (vehicle current), and the player sits in none".into(),
                    ));
                }
                set_invincible(car)?;
                Some(car)
            }
            _ => None,
        };
        let held = car.unwrap_or(me);
        freeze(held, true)?;
        teleport(held, p.x, p.y, HOLD_Z)?;
        Ok(Phase::FileGround(Instant::now(), car))
    }

    /// A file's route, held over its first point: once the ground there is
    /// in (or, where the point has a height, after [`GROUND_WAIT`] anyway),
    /// the vehicle put there or made there.
    fn file_ground(&mut self, since: Instant, car: Option<Entity>) -> Step<Phase> {
        let name = self.route.name();
        let plan = the_plan();
        let (p, next) = (plan.points[0], plan.points[1]);
        let v = vector(p.x, p.y, HOLD_Z - 200.0);
        call(REQUEST_COLLISION_AT_COORD, &[v[0], v[1]])?;
        let ground = ground_z(p.x, p.y)?;
        let late = since.elapsed() > GROUND_WAIT;
        let z = match (ground, p.z) {
            // Where the point has a height (a recorded one: a boat over the
            // sea bed, a road on a bridge), that one.
            (Some(g), z) => z.unwrap_or(g),
            (None, Some(z)) if late => {
                tracing::warn!(
                    "bench route {name}: the ground at the first point ({:.0}, {:.0}) did not load in {} s; going on at the point's height",
                    p.x,
                    p.y,
                    GROUND_WAIT.as_secs()
                );
                z
            }
            (None, None) if late => {
                return Err(RouteError::Failed(format!(
                    "the ground at the first point ({:.0}, {:.0}) did not load in {} s",
                    p.x,
                    p.y,
                    GROUND_WAIT.as_secs()
                )));
            }
            (None, _) => return Ok(Phase::FileGround(since, car)),
        };
        let facing = heading(p.xy(), next.xy());
        let me = player()?;
        if let Some(car) = car {
            teleport(car, p.x, p.y, z + 0.5)?;
            call(SET_ENTITY_HEADING, &[car.0[0], car.0[1], f(facing)])?;
            let model = model_value(car)? as u32;
            return self.start_file_route(car, Some(model), z);
        }
        match plan.vehicle {
            Vehicle::Key(key) => {
                teleport(me, p.x + 3.0, p.y, z + 1.0)?;
                freeze(me, false)?;
                match spawn_model(key, p.x, p.y, z + 0.5, facing) {
                    Ok(spawning) => Ok(Phase::FileSpawn(spawning, z)),
                    Err(e @ RouteError::Failed(_)) if plan.mode == Mode::Flight => {
                        tracing::warn!("bench route {name}: no vehicle ({e}); flying the player on foot");
                        self.start_file_route(me, None, z)
                    }
                    Err(e) => Err(e),
                }
            }
            _ => {
                teleport(me, p.x, p.y, z + 1.0)?;
                self.start_file_route(me, None, z)
            }
        }
    }

    /// A file's route under way: `mover` (a vehicle of `model`, or the
    /// player) flown or driven along the points; `z` the first point's
    /// height.
    fn start_file_route(&self, mover: Entity, model: Option<u32>, z: f32) -> Step<Phase> {
        let plan = the_plan();
        if plan.mode == Mode::Flight {
            set_invincible(mover)?;
            call(SET_ENTITY_COLLISION, &[mover.0[0], mover.0[1], flag(false), flag(false), flag(false)])?;
            freeze(mover, true)?;
            say_started(self.route, self.frame);
            let now = Instant::now();
            return Ok(Phase::Path(PathRun {
                name: self.route.name(),
                mover,
                path: Path::new(&plan.points, plan.looped),
                speed: plan.speed,
                height: plan.height,
                sweep: plan.sweep,
                at_end: plan.at_end,
                start: now,
                run_start: now,
                last: now,
                ground: Some(z),
                laps: 0,
                restarts: 0,
                finished: false,
                next_position: POSITION_EVERY,
            }));
        }
        let Some(model) = model else {
            return Err(RouteError::Failed(format!("mode {} has no vehicle", plan.mode.name())));
        };
        freeze(mover, false)?;
        let drive = self.start_drive(mover, model, z, plan.points.clone(), plan.looped, plan.at_end, plan.speed, plan.reach, false)?;
        Ok(Phase::Drive(drive))
    }

    /// Time, weather and wanted level; the player invincible and held over
    /// the route's start (the same start from any save) until its ground
    /// loads.
    fn setup(&mut self) -> Step<Phase> {
        let name = self.route.name();
        let hour = self.route.hour();
        fix_time_and_weather(hour, 0, self.weather.1)?;
        let me = player()?;
        set_invincible(me)?;
        let (x, y) = start_point(self.route);
        if self.route.flies() {
            tracing::info!(
                "bench route {name}: setting up: {hour:02}:00 (clock paused), weather {} (held), no wanted level; the player held over the \
                 corner ({x:.0}, {y:.0}) until the ground loads, a Blista there, then a flight around the {:.0} m square, {:.0} m up, \
                 {:.0} m/s{}",
                self.weather.0,
                DOWNTOWN_SIDE,
                DOWNTOWN_UP,
                self.speed,
                if self.task { ", the player given a driving task along each edge (VICTORY_BENCH_ROUTE_TASK)" } else { "" }
            );
        } else {
            tracing::info!(
                "bench route {name}: setting up: {hour:02}:00 (clock paused), weather {} (held), no wanted level; the player held over \
                 ({x:.0}, {y:.0}) until the ground loads, then a Blista the game's AI drives between {} waypoints with traffic",
                self.weather.0,
                DRIVE_WAYPOINTS.len()
            );
        }
        // Held over the start while the area streams in; the collision is
        // asked for each frame until the ground is found.
        freeze(me, true)?;
        teleport(me, x, y, HOLD_Z)?;
        Ok(Phase::Ground(Instant::now()))
    }

    /// The flight's start: `mover` (the car, whose model is given, or the
    /// player) made invincible, without collision and frozen in place; then
    /// moved each frame.
    fn start_flight(&self, mover: Entity, model: Option<u32>) -> Step<Flight> {
        set_invincible(mover)?;
        call(SET_ENTITY_COLLISION, &[mover.0[0], mover.0[1], flag(false), flag(false), flag(false)])?;
        freeze(mover, true)?;
        say_started(self.route, self.frame);
        let now = Instant::now();
        Ok(Flight {
            route: self.route,
            mover,
            model,
            task: self.task && model.is_some(),
            tasked_edge: None,
            start: now,
            last: now,
            speed: self.speed,
            ground: None,
            laps: 0,
            next_position: POSITION_EVERY,
        })
    }
}

impl Flight {
    /// One frame of the flight, as ViceMenu's `flybench`.
    fn step(&mut self, frame: i64) -> Step<()> {
        let name = self.route.name();
        let now = Instant::now();
        let t = now.duration_since(self.start).as_secs_f32();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        let ((x, y), heading, laps) = downtown_at(t, self.speed);
        // Follow the ground, smoothed over time (the same path at any frame
        // rate); the last height where it has not streamed in yet.
        self.ground = smooth_ground(self.ground, ground_z(x, y)?, dt);
        let z = downtown_height(self.ground);
        let p = vector(x, y, z);
        let e = self.mover;
        call(SET_ENTITY_COORDS_NO_OFFSET, &[e.0[0], e.0[1], p[0], p[1], 0, 0, 0, f(0.0)])?;
        call(SET_ENTITY_HEADING, &[e.0[0], e.0[1], f(heading)])?;
        call(SET_CAM_RELATIVE, &[f(downtown_sweep(t)), f(-0.15)])?;
        let (_, edge, along) = downtown_progress(t, self.speed);
        if let (true, Some(model)) = (self.task && self.tasked_edge != Some(edge), self.model) {
            // A driving task toward the edge's end, as the drive's player has
            // one: the drive never showed the game's idle camera, the untasked
            // flight did (letterbox, the HUD gone, cuts to other angles). The
            // car stays frozen and placed by us; the task only keeps the
            // player busy. Seated again first if the player left the car.
            let me = player()?;
            if !vehicle_of(me)?.valid() {
                tracing::warn!("bench route {name}: the player was out of the car; seated again");
                seat(me, e)?;
            }
            let (cx, cy) = downtown_corner(edge + 1);
            let goal = vector(cx, cy, z);
            call(
                TASK_VEHICLE_DRIVE_TO_COORD,
                &[me.0[0], me.0[1], e.0[0], e.0[1], goal[0], goal[1], f(self.speed), int(1), u64::from(model), int(DRIVING_STYLE), f(25.0), f(-1.0)],
            )?;
            self.tasked_edge = Some(edge);
        }
        if laps != self.laps {
            self.laps = laps;
            tracing::info!("bench route {name}: lap {laps} done, {t:.0} s after the start");
        }
        if f64::from(t) >= self.next_position {
            self.next_position += POSITION_EVERY;
            tracing::info!(
                "bench route {name}: at {t:.0} s, frame {frame}: lap {laps}, edge {} of 4 ({}), {along:.0} m along the lap ({:.0} %), at \
                 ({x:.0}, {y:.0}, {z:.0})",
                edge + 1,
                EDGE_NAMES[edge],
                100.0 * along / (4.0 * DOWNTOWN_SIDE)
            );
        }
        Ok(())
    }
}

impl Drive {
    /// The height a point is driven to: its own, or the start's ground.
    fn z_of(&self, p: Point) -> f32 {
        p.z.unwrap_or(self.ground)
    }

    /// Puts `car` at point `k`, facing point `to`, for the AI to drive on.
    fn put_back(&self, car: Entity, k: usize, to: usize) -> Step<(f32, f32)> {
        let (p, q) = (self.points[k], self.points[to]);
        let z = match p.z {
            Some(z) => z,
            None => ground_z(p.x, p.y)?.unwrap_or(self.ground),
        };
        teleport(car, p.x, p.y, z + 0.5)?;
        call(SET_ENTITY_HEADING, &[car.0[0], car.0[1], f(heading(p.xy(), q.xy()))])?;
        Ok(p.xy())
    }

    /// One frame of the drive, as ViceMenu's `stresstest`.
    fn step(&mut self, frame: i64) -> Step<()> {
        let name = self.name;
        let now = Instant::now();
        let t = now.duration_since(self.start).as_secs_f64();
        let me = player()?;
        // The car the player is in (references to it need not compare equal
        // to the one the create gave).
        let car = vehicle_of(me)?;
        if !car.valid() {
            // (Also the first frames after being seated.)
            if self.last_reseat.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2)) {
                return Ok(());
            }
            let exists = call(DOES_ENTITY_EXIST, &[self.car.0[0], self.car.0[1]])?[0] & 0xff != 0;
            if !exists || self.reseats >= 10 {
                return Err(RouteError::Failed(format!(
                    "the player is out of the route's car and cannot be put back (car exists: {exists}, seated again {} times)",
                    self.reseats
                )));
            }
            self.reseats += 1;
            self.last_reseat = Some(now);
            tracing::warn!(times = self.reseats, "bench route {name}: the player left the car; seated again");
            seat(me, self.car)?;
            self.tasked = false;
            return Ok(());
        }
        if self.finished {
            if t >= self.next_position {
                self.next_position += POSITION_EVERY;
                let (x, y, _) = coords(car)?;
                tracing::info!("bench route {name}: at {t:.0} s, frame {frame}: finished, at ({x:.0}, {y:.0}), {:.0} m driven", self.driven);
            }
            return Ok(());
        }
        let n = self.points.len();
        let goal = self.points[self.goal];
        let (gx, gy) = goal.xy();
        if !self.tasked {
            set_invincible(car)?;
            call(SET_DRIVER_ABILITY, &[me.0[0], me.0[1], f(1.0)])?;
            // Points without a height are taken at the start's (as
            // `stresstest` gives its own).
            let goal = vector(gx, gy, self.z_of(goal));
            call(
                TASK_VEHICLE_DRIVE_TO_COORD,
                &[
                    me.0[0],
                    me.0[1],
                    car.0[0],
                    car.0[1],
                    goal[0],
                    goal[1],
                    f(self.cruise),
                    int(1),
                    u64::from(self.model),
                    int(DRIVING_STYLE),
                    f(25.0),
                    f(-1.0),
                ],
            )?;
            self.tasked = true;
        }
        let (x, y, _) = coords(car)?;
        let speed = speed_of(car)?;
        if let Some((lx, ly)) = self.last_at {
            let step = ((x - lx).powi(2) + (y - ly).powi(2)).sqrt();
            if step < 50.0 {
                self.driven += step;
            }
        }
        self.last_at = Some((x, y));
        let dist = ((x - gx).powi(2) + (y - gy).powi(2)).sqrt();
        if self.stall.step(t, speed) {
            // Stuck (a tree, a wall, a car across the road): put back at the
            // point left last, facing the one driven to, and tasked again.
            let (px, py) = self.put_back(car, (self.goal + n - 1) % n, self.goal)?;
            self.unsticks += 1;
            self.tasked = false;
            self.last_at = None;
            tracing::warn!(
                times = self.unsticks,
                "bench route {name}: stuck at ({x:.0}, {y:.0}) for {STALL_S:.0} s on leg {}; the car put back at ({px:.0}, {py:.0})",
                self.legs + 1
            );
            return Ok(());
        }
        let taken = now.duration_since(self.leg_start);
        if dist < self.reach || taken > LEG_LIMIT {
            let reached = dist < self.reach;
            if self.every_leg || !reached {
                let how = if reached {
                    "reached".to_owned()
                } else {
                    format!("skipped ({dist:.0} m short at ({x:.0}, {y:.0}), {:.0} km/h)", speed * 3.6)
                };
                tracing::info!("bench route {name}: leg {} to ({gx:.0}, {gy:.0}) {how} in {:.0} s", self.legs + 1, taken.as_secs_f32());
            }
            self.legs += 1;
            self.leg_start = now;
            self.tasked = false;
            if self.goal + 1 == n && !self.looped {
                tracing::info!(
                    "bench route {name}: finished: the last point reached {t:.0} s after the start ({:.0} m driven)",
                    self.driven
                );
                if self.at_end == AtEnd::Stay {
                    self.finished = true;
                    return Ok(());
                }
                self.restarts += 1;
                self.put_back(car, 0, 1)?;
                self.last_at = None;
                self.goal = 1;
                tracing::info!(times = self.restarts, "bench route {name}: again from the first point");
                return Ok(());
            }
            self.goal = (self.goal + 1) % n;
            if self.looped && self.legs % n as u32 == 0 {
                tracing::info!(
                    "bench route {name}: lap {} done in {:.0} s",
                    self.legs / n as u32,
                    now.duration_since(self.lap_start).as_secs_f32()
                );
                self.lap_start = now;
            }
        }
        if t >= self.next_position {
            self.next_position += POSITION_EVERY;
            let of = if self.every_leg { String::new() } else { format!(" (point {} of {n})", self.goal + 1) };
            tracing::info!(
                "bench route {name}: at {t:.0} s, frame {frame}: leg {} to ({gx:.0}, {gy:.0}){of}, {dist:.0} m to go, {:.0} m driven, at                  ({x:.0}, {y:.0}), {:.0} km/h",
                self.legs + 1,
                self.driven,
                speed * 3.6
            );
        }
        Ok(())
    }
}

/// The route read from the file (set before anything is hooked for one).
fn the_plan() -> &'static Plan {
    PLAN.get().expect("a file route without its plan")
}

/// A file's flight along its points.
struct PathRun {
    name: &'static str,
    mover: Entity,
    path: Path,
    speed: f32,
    height: f32,
    sweep: bool,
    at_end: AtEnd,
    /// The route's start (for the lines), and this run's along the points
    /// (a one-way route that restarts begins a new one).
    start: Instant,
    run_start: Instant,
    last: Instant,
    /// The smoothed ground, for points without a height.
    ground: Option<f32>,
    laps: u32,
    restarts: u32,
    finished: bool,
    next_position: f64,
}

impl PathRun {
    fn step(&mut self, frame: i64) -> Step<()> {
        let name = self.name;
        let now = Instant::now();
        let t = now.duration_since(self.start).as_secs_f32();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        let mut on = self.path.at(now.duration_since(self.run_start).as_secs_f32() * self.speed);
        if on.ended && !self.finished {
            self.finished = true;
            tracing::info!("bench route {name}: finished: the last point reached {t:.0} s after the start ({:.0} m)", self.path.total);
            if self.at_end == AtEnd::Restart {
                self.restarts += 1;
                self.finished = false;
                self.run_start = now;
                tracing::info!(times = self.restarts, "bench route {name}: again from the first point");
                on = self.path.at(0.0);
            }
        }
        let z = match on.z {
            Some(z) => z + self.height,
            None => {
                self.ground = smooth_ground(self.ground, ground_z(on.x, on.y)?, dt);
                self.ground.unwrap_or(DOWNTOWN_GROUND) + self.height
            }
        };
        let p = vector(on.x, on.y, z);
        let e = self.mover;
        call(SET_ENTITY_COORDS_NO_OFFSET, &[e.0[0], e.0[1], p[0], p[1], 0, 0, 0, f(0.0)])?;
        call(SET_ENTITY_HEADING, &[e.0[0], e.0[1], f(on.heading)])?;
        if self.sweep {
            call(SET_CAM_RELATIVE, &[f(downtown_sweep(t)), f(-0.15)])?;
        }
        if on.laps != self.laps {
            self.laps = on.laps;
            tracing::info!("bench route {name}: lap {} done, {t:.0} s after the start", on.laps);
        }
        if f64::from(t) >= self.next_position {
            self.next_position += POSITION_EVERY;
            tracing::info!(
                "bench route {name}: at {t:.0} s, frame {frame}: {} {}, segment {} of {}, {:.0} m along ({:.0} %), at ({:.0}, {:.0}, {z:.0}){}",
                if self.path.looped { "lap" } else { "run" },
                if self.path.looped { self.laps } else { self.restarts },
                on.segment + 1,
                self.path.segments(),
                on.along,
                100.0 * on.along / self.path.total,
                on.x,
                on.y,
                if self.finished { ", finished" } else { "" }
            );
        }
        Ok(())
    }
}

/// The recorder writes a line this often.
const RECORD_EVERY: Duration = Duration::from_secs(2);

/// The position recorder (`VICTORY_BENCH_ROUTE_RECORD`).
struct Recorder {
    file: std::fs::File,
    path: String,
    /// The first line's time (none before it).
    first: Option<Instant>,
    next: Instant,
    last_at: Option<(f32, f32)>,
    lines: u32,
}

impl Recorder {
    fn new(file: std::fs::File, path: String) -> Recorder {
        Recorder { file, path, first: None, next: Instant::now(), last_at: None, lines: 0 }
    }

    fn write(&mut self, text: &str) -> Step<()> {
        use std::io::Write;
        self.file
            .write_all(text.as_bytes())
            .and_then(|()| self.file.flush())
            .map_err(|e| RouteError::Failed(format!("writing {} failed ({e})", self.path)))
    }

    /// One line every [`RECORD_EVERY`] while the player is in the world.
    fn step(&mut self) -> Step<()> {
        let now = Instant::now();
        if now < self.next {
            return Ok(());
        }
        self.next = now + RECORD_EVERY;
        let me = player()?;
        if !me.valid() {
            return Ok(());
        }
        let car = vehicle_of(me)?;
        let what = if car.valid() { car } else { me };
        let (x, y, z) = coords(what)?;
        let speed = speed_of(what)?;
        let model = if car.valid() { Some(model_value(car)?) } else { None };
        let below = ground_z(x, y)?.map(|g| z - g);
        // The heading of travel since the last line (none standing still).
        let facing = self.last_at.filter(|l| (x - l.0).hypot(y - l.1) > 0.5).map(|l| heading(l, (x, y)));
        self.last_at = Some((x, y));
        let first = *self.first.get_or_insert(now);
        if self.lines == 0 {
            self.write(&plan::record_header("game build 1.0.2.1", car.valid(), below, z))?;
        }
        let line = plan::record_line(now.duration_since(first).as_secs_f64(), (x, y, z), facing, car.valid(), speed, model, below);
        self.write(&format!("{line}\n"))?;
        self.lines += 1;
        if self.lines % 30 == 1 {
            tracing::info!(lines = self.lines, "bench route record: {line}");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The tick
// ---------------------------------------------------------------------------

/// Seconds since the process started (its creation time, as Windows keeps
/// it).
fn process_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: our own process's times into our own structs.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return 0.0;
    }
    let created = filetime_unix_seconds(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    (now - created).max(0.0)
}

fn int_result(n: Native) -> Step<i64> {
    Ok(i64::from(call(n, &[])?[0] as u32 as i32))
}

/// Once per game frame, in the elected script thread: one step of the route.
fn tick() {
    let frame = match int_result(GET_FRAME_COUNT) {
        Ok(f) => f,
        Err(e) => return stop(&e),
    };
    if frame == LAST_FRAME.load(Ordering::Relaxed) {
        return;
    }
    let thread = match int_result(GET_ID_OF_THIS_THREAD) {
        Ok(t) if t > 0 => t,
        Ok(_) => return,
        Err(e) => return stop(&e),
    };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(driver) = state.as_mut() else {
        return;
    };
    if !driver.election.elected(frame, thread) {
        return;
    }
    LAST_FRAME.store(frame, Ordering::Relaxed);
    driver.frame = frame;
    if let Err(e) = driver.step() {
        driver.phase = Phase::Stopped;
        drop(state);
        stop(&e);
    }
}

/// Ends the route after `e` (the game goes on; the hook only passes calls on).
fn stop(e: &RouteError) {
    if !DONE.swap(true, Ordering::Relaxed) {
        tracing::warn!("bench route {}: stopped: {e}; the game goes on without the route", route_name());
    }
}

/// In front of PLAYER_PED_ID's handler (its detour: `ctx` the native
/// context; the other arguments are passed on as they came).
extern "system" fn player_ped_id(ctx: usize, b: usize, c: usize, d: usize) -> usize {
    // SAFETY: the game passes its native context (a negative argument count:
    // a query of the native's id, not a call).
    let query = ctx == 0 || unsafe { (*(ctx as *const NativeContext)).argc } < 0;
    if !query && !DONE.load(Ordering::Relaxed) && TICKING.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
        if std::panic::catch_unwind(tick).is_err() {
            stop(&RouteError::Failed("a step panicked".into()));
        }
        TICKING.store(false, Ordering::Release);
    }
    // SAFETY: the trampoline runs the handler's moved head, then the rest of
    // it, with the game's arguments.
    let original: extern "system" fn(usize, usize, usize, usize) -> usize =
        unsafe { std::mem::transmute(TRAMPOLINE.load(Ordering::Relaxed)) };
    original(ctx, b, c, d)
}

/// The detour of PLAYER_PED_ID's handler.
const DETOUR: [crate::title_buffers::Function; 1] = [crate::title_buffers::Function {
    name: "PLAYER_PED_ID",
    at: 0x450_4480,
    head: &PLAYER_PED_ID_HEAD,
    moved: PLAYER_PED_ID_MOVED,
}];

/// Hooks PLAYER_PED_ID's handler when `VICTORY_BENCH_ROUTE` names a route;
/// `world_in` says when the world is in (the scripted input's play clock,
/// waited for only where scripted input runs). On another game build, or
/// with any handler or head not as expected, the route is off and nothing is
/// hooked (one line says which offset differs).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs
/// yet.
pub unsafe fn apply_asked(base: usize, size: usize, world_in: fn() -> bool) {
    let set = |v: &str| std::env::var(v).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let record = set("VICTORY_BENCH_ROUTE_RECORD");
    let asked = set("VICTORY_BENCH_ROUTE");
    let route = match (&record, &asked) {
        (None, None) => return,
        (Some(_), asked) => {
            if let Some(asked) = asked {
                tracing::warn!(asked = %asked, "bench route: VICTORY_BENCH_ROUTE_RECORD is set: recording, no route runs");
            }
            Route::Record
        }
        (None, Some(asked)) => match asked.strip_prefix("file:") {
            Some(path) => {
                let text = match std::fs::read_to_string(path.trim()) {
                    Ok(text) => text,
                    Err(e) => return tracing::warn!("bench route: off, the route file {} cannot be read ({e}): nothing hooked", path.trim()),
                };
                let stem = std::path::Path::new(path.trim()).file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                match plan::parse(&text, stem) {
                    Ok(plan) => {
                        let _ = ROUTE_NAME.set(Box::leak(plan.name.clone().into_boxed_str()));
                        let _ = PLAN.set(plan);
                        Route::File
                    }
                    Err(why) => return tracing::warn!("bench route: off, the route file {}: {why}: nothing hooked", path.trim()),
                }
            }
            None => match Route::parse(asked) {
                Some(route) => route,
                None => return tracing::warn!(asked = %asked, "bench route: off, not a route (downtown, drive, night or file:<path>)"),
            },
        },
    };
    let name = route.name();
    let off = |why: &str| tracing::warn!("bench route {name}: off, {why}: nothing hooked");
    let read = |rva: usize, len: usize| -> Option<Vec<u8>> {
        let end = rva.checked_add(len)?;
        if end > size || !readable((base + rva) as u64, len) {
            return None;
        }
        // SAFETY: inside the mapped image and readable (checked above).
        Some(unsafe { std::slice::from_raw_parts((base + rva) as *const u8, len) }.to_vec())
    };
    // The PE header's timestamp.
    let stamp = read(0x3c, 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .and_then(|pe| read(pe + 8, 4))
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if stamp != Some(BUILD) {
        return off(&format!("the image's PE timestamp (title+0x3c -> +8) is {stamp:?}, the routes know game build 1.0.2.1 ({BUILD}) only"));
    }
    if let Err(why) = check(&read, NATIVES, &HEADS) {
        return off(&why);
    }
    // The recorder's file, made new now (a file that cannot be made: off).
    let record = match record {
        Some(path) => match std::fs::File::create(&path) {
            Ok(file) => Some((file, path)),
            Err(e) => return off(&format!("the recording file {path} cannot be made ({e})")),
        },
        None => None,
    };
    BASE.store(base, Ordering::Relaxed);
    IMAGE_SIZE.store(size, Ordering::Relaxed);
    let _ = ROUTE_NAME.set(name);
    let _ = WORLD_IN.set(world_in);
    let wait_for_play = ["VICTORY_INPUT_PLAY", "VICTORY_INPUT_SCRIPT", "VICTORY_INPUT_AUTOADVANCE"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty()));
    // The recorder starts as soon as the world and the player are in.
    let after = if route == Route::Record { 0.0 } else { parse_after(std::env::var("VICTORY_BENCH_ROUTE_AFTER_S").ok().as_deref()) };
    let speed = parse_speed(std::env::var("VICTORY_BENCH_ROUTE_SPEED").ok().as_deref());
    let asked_weather = std::env::var("VICTORY_BENCH_ROUTE_WEATHER").ok();
    // A file's weather, unless VICTORY_BENCH_ROUTE_WEATHER says another.
    let weather = match (PLAN.get(), &asked_weather) {
        (Some(plan), None) => plan.weather_or(&parse_weather(None)),
        _ => parse_weather(asked_weather.as_deref()),
    };
    let task = parse_task(std::env::var("VICTORY_BENCH_ROUTE_TASK").ok().as_deref());
    let said_weather = weather.0.clone();
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Driver {
        route,
        phase: Phase::Wait,
        election: Election::default(),
        arming: Arming::default(),
        wait_for_play,
        after,
        speed,
        weather,
        task,
        record,
        hooked_at: Instant::now(),
        said_waiting: false,
        frame: -1,
    });
    let ours: extern "system" fn(usize, usize, usize, usize) -> usize = player_ped_id;
    // SAFETY: as the caller says; ours is a function of that signature that
    // lives as long as the process and does not unwind.
    match unsafe { crate::title_buffers::apply(base, size, &DETOUR, &[("PLAYER_PED_ID", ours as usize)]) } {
        Ok(trampolines) => TRAMPOLINE.store(trampolines[0], Ordering::Relaxed),
        Err(why) => {
            DONE.store(true, Ordering::Relaxed);
            return off(&format!("PLAYER_PED_ID's handler at title+{:#x} could not be detoured ({why:?})", DETOUR[0].at));
        }
    }
    if route == Route::Record {
        return tracing::info!(
            natives = NATIVES.len(),
            wait_for_play,
            "bench route record: natives checked, hooked at PLAYER_PED_ID (title+{:#x}); writes the player's position to {} every              {:.0} s {} the player is in; no route runs",
            DETOUR[0].at,
            std::env::var("VICTORY_BENCH_ROUTE_RECORD").unwrap_or_default().trim(),
            RECORD_EVERY.as_secs_f32(),
            if wait_for_play { "once the play clock has started and" } else { "once" }
        );
    }
    if let Some(plan) = PLAN.get() {
        tracing::info!(
            "bench route {name}: read from {}: mode {}, {} points ({} read, closer than {:.0} m thinned), {:.0} m, {}",
            asked.as_deref().unwrap_or("").trim_start_matches("file:").trim(),
            plan.mode.name(),
            plan.points.len(),
            plan.read,
            plan.thin,
            plan.length(),
            if plan.looped { "a loop" } else { "one way" }
        );
    }
    let speed = match (route, PLAN.get()) {
        (_, Some(plan)) => plan.speed,
        (r, None) if r.flies() => speed,
        _ => DRIVE_CRUISE,
    };
    tracing::info!(
        natives = NATIVES.len(),
        wait_for_play,
        after_s = after,
        speed,
        hour = route.hour(),
        weather = %said_weather,
        task = task && route.flies(),
        "bench route {name}: natives checked, hooked at PLAYER_PED_ID (title+{:#x}); starts {} the player is in, after {after:.0} s more",
        DETOUR[0].at,
        if wait_for_play { "once the play clock has started and" } else { "once" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn vectors_take_two_cells() {
        let v = vector(1.0, 2.0, 3.0);
        assert_eq!(v[0] as u32, 1.0f32.to_bits());
        assert_eq!((v[0] >> 32) as u32, 2.0f32.to_bits());
        assert_eq!(v[1], u64::from(3.0f32.to_bits()));
        assert_eq!(int(-1), 0xffff_ffff);
        assert_eq!(joaat(b"sunny"), joaat(b"SUNNY"));
    }

    #[test]
    fn routes_and_switches_parse() {
        assert_eq!(Route::parse("downtown"), Some(Route::Downtown));
        assert_eq!(Route::parse(" Drive "), Some(Route::Drive));
        assert_eq!(Route::parse("beach"), None);
        assert_eq!(Route::Drive.name(), "drive");
        assert_eq!(parse_after(None), AFTER_S);
        assert_eq!(parse_after(Some(" 45 ")), 45.0);
        assert_eq!(parse_after(Some("0")), 0.0);
        assert_eq!(parse_after(Some("-3")), AFTER_S);
        assert_eq!(parse_after(Some("soon")), AFTER_S);
        assert_eq!(parse_speed(None), DOWNTOWN_SPEED);
        assert_eq!(parse_speed(Some("60")), 60.0);
        assert_eq!(parse_speed(Some("500")), DOWNTOWN_SPEED);
        assert_eq!(Route::parse("NIGHT"), Some(Route::Night));
        assert!(Route::Night.flies() && Route::Downtown.flies() && !Route::Drive.flies());
        assert_eq!((Route::Night.hour(), Route::Downtown.hour(), Route::Drive.hour()), (23, 12, 12));
        assert_eq!(parse_weather(None), ("sunny".to_owned(), joaat(b"sunny")));
        assert_eq!(parse_weather(Some(" Rain ")), ("rain".to_owned(), joaat(b"rain")));
        assert_eq!(parse_weather(Some("rain; drop")).0, "sunny");
        assert_eq!(parse_weather(Some("")).0, "sunny");
        assert!(!parse_task(None) && parse_task(Some(" 1 ")) && !parse_task(Some("0")));
        assert_eq!(Route::parse("record"), None);
        assert_eq!(Route::Record.name(), "record");
        assert!(!Route::File.flies() && !Route::Record.flies());
    }

    #[test]
    fn the_flight_goes_around_the_square() {
        let ((x, y), h, laps) = downtown_at(0.0, 30.0);
        assert!(close(x, -2600.0) && close(y, -1000.0) && laps == 0);
        // East first (heading -90: the game's headings turn left from north).
        assert!(close(h, -90.0));
        let ((x, y), h, _) = downtown_at(40.0, 30.0);
        assert!(close(x, -1400.0) && close(y, -1000.0) && close(h, -90.0));
        let ((x, y), h, _) = downtown_at(100.0, 30.0);
        assert!(close(x, -200.0) && close(y, -400.0) && close(h, 0.0));
        // North edge westward, then south.
        let ((x, y), h, _) = downtown_at(200.0, 30.0);
        assert!(close(x, -1400.0) && close(y, 1400.0) && close(h, 90.0));
        let ((x, y), h, _) = downtown_at(300.0, 30.0);
        assert!(close(x, -2600.0) && close(y, -400.0) && close(h.abs(), 180.0));
        let ((x, y), _, laps) = downtown_at(330.0, 30.0);
        assert!(close(x, -2300.0) && close(y, -1000.0) && laps == 1);
        // Twice as fast: a lap in half the time.
        assert_eq!(downtown_at(160.0, 60.0).2, 1);
        assert_eq!(downtown_at(-5.0, 30.0).0, DOWNTOWN_CORNER);
    }

    #[test]
    fn the_camera_sweeps_sixty_degrees_each_way() {
        assert!(close(downtown_sweep(0.0), 0.0));
        assert!(close(downtown_sweep(1.5), 60f32.to_radians()));
        assert!(close(downtown_sweep(4.5), -60f32.to_radians()));
        assert!(close(downtown_sweep(6.0), 0.0));
        assert!((0..600).all(|i| downtown_sweep(i as f32 * 0.1).abs() <= 60f32.to_radians() + 1e-4));
    }

    #[test]
    fn the_flight_follows_the_smoothed_ground() {
        assert!(close(downtown_height(None), 45.0));
        assert!(close(downtown_height(Some(100.0)), 140.0));
        assert!(close(downtown_height(Some(-20.0)), 45.0));
        assert_eq!(smooth_ground(None, None, 0.02), None);
        assert_eq!(smooth_ground(None, Some(30.0), 0.02), Some(30.0));
        assert_eq!(smooth_ground(Some(30.0), None, 0.02), Some(30.0));
        // One frame at 60 fps: about the fork's old 5 % a frame.
        assert!((smooth_ground(Some(0.0), Some(100.0), 1.0 / 60.0).unwrap() - 4.925).abs() < 0.01);
        // A step of 100 m: the same height after the same time at 30 and at
        // 60 fps; half of it in 0.23 s, nearly all in 1.5 s.
        let after = |fps: u32, seconds: f32| {
            let mut h = Some(0.0);
            for _ in 0..(seconds * fps as f32).round() as u32 {
                h = smooth_ground(h, Some(100.0), 1.0 / fps as f32);
            }
            h.unwrap()
        };
        assert!((after(30, 1.0) - after(60, 1.0)).abs() < 0.01);
        assert!((after(60, 0.2287) - 50.0).abs() < 1.0);
        assert!(after(30, 1.5) > 98.9);
        // A long stall (a frame of seconds) moves at most one second's worth.
        assert!((smooth_ground(Some(0.0), Some(100.0), 10.0).unwrap() - 95.17).abs() < 0.05);
    }

    #[test]
    fn positions_are_told_by_edge_and_metres() {
        assert_eq!(downtown_progress(0.0, 30.0), (0, 0, 0.0));
        let (lap, edge, along) = downtown_progress(100.0, 30.0);
        assert!(lap == 0 && edge == 1 && close(along, 3000.0));
        let (lap, edge, along) = downtown_progress(330.0, 30.0);
        assert!(lap == 1 && edge == 0 && close(along, 300.0));
        assert_eq!(downtown_progress(319.9, 30.0).1, 3);
        // The corners are where the flight turns, and each edge heads to the next.
        for k in 0..4 {
            let at = downtown_at(k as f32 * DOWNTOWN_SIDE / 30.0, 30.0).0;
            let c = downtown_corner(k);
            assert!(close(at.0, c.0) && close(at.1, c.1), "corner {k}");
        }
        assert_eq!(downtown_corner(4), DOWNTOWN_CORNER);
        assert_eq!(EDGE_NAMES[downtown_progress(150.0, 30.0).1], "north");
        assert_eq!(start_point(Route::Night), DOWNTOWN_CORNER);
        assert_eq!(start_point(Route::Drive), DRIVE_WAYPOINTS[0]);
        assert!(close(start_heading(Route::Downtown), -90.0));
    }

    #[test]
    fn a_car_slow_for_twenty_seconds_is_stuck() {
        let mut w = StallWatch::default();
        assert!(!w.step(0.0, 0.0));
        assert!(!w.step(19.9, 0.5));
        // Moving again: the count starts over.
        assert!(!w.step(20.0, 8.0));
        assert!(!w.step(21.0, 0.0));
        assert!(!w.step(40.9, 0.0));
        assert!(w.step(41.0, 0.0));
        // And over again after it said so.
        assert!(!w.step(42.0, 0.0));
        assert!(w.step(62.0, 0.0));
    }

    #[test]
    fn the_drive_starts_toward_the_first_leg() {
        let h = heading(DRIVE_WAYPOINTS[0], DRIVE_WAYPOINTS[1]);
        // South-east: between east (-90) and south (-180).
        assert!(h < -90.0 && h > -180.0);
        assert!(close(start_heading(Route::Drive), h));
        assert!(close(heading((0.0, 0.0), (0.0, 1.0)), 0.0));
        assert!(close(heading((0.0, 0.0), (-1.0, 0.0)), 90.0));
        // Each leg is shorter than the leg limit allows at a crawl.
        for i in 0..DRIVE_WAYPOINTS.len() {
            let (a, b) = (DRIVE_WAYPOINTS[i], DRIVE_WAYPOINTS[(i + 1) % DRIVE_WAYPOINTS.len()]);
            let d = ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
            assert!(d > REACHED_M && d < 1000.0, "leg {i}: {d} m");
        }
    }

    #[test]
    fn the_route_starts_after_the_world_and_player_hold() {
        let mut a = Arming::default();
        assert_eq!(a.step(0.0, false, true, 20.0), Arm::Wait);
        assert_eq!(a.step(1.0, true, false, 20.0), Arm::Wait);
        assert_eq!(a.step(2.0, true, true, 20.0), Arm::Armed);
        assert_eq!(a.step(21.9, true, true, 20.0), Arm::Wait);
        // A loading screen in between: counted again from when both are back.
        assert_eq!(a.step(10.0, false, true, 20.0), Arm::Broken);
        assert_eq!(a.step(11.0, true, true, 20.0), Arm::Armed);
        assert_eq!(a.step(30.9, true, true, 20.0), Arm::Wait);
        assert_eq!(a.step(31.0, true, true, 20.0), Arm::Go);
        let mut a = Arming::default();
        assert_eq!(a.step(5.0, true, true, 0.0), Arm::Go);
    }

    #[test]
    fn the_thread_calling_on_most_frames_is_elected() {
        let mut e = Election::default();
        // Thread 7 calls on every frame, 9 on every other; nothing is
        // elected for the first 60 frames.
        for frame in 0..60 {
            assert!(!e.elected(frame, 7));
            if frame % 2 == 0 {
                assert!(!e.elected(frame, 9));
            }
        }
        assert!(e.elected(60, 7));
        assert!(!e.elected(60, 9));
        assert!(e.elected(61, 7));
        // 7 stops: 9 is not taken until 7 has been gone 90 frames, then an
        // election runs again.
        assert!(!e.elected(100, 9));
        assert!(!e.elected(152, 9));
        for frame in 153..212 {
            assert!(!e.elected(frame, 9));
        }
        assert!(e.elected(212, 9));
    }

    /// A made-up image: handlers of the usual shape at the natives' offsets
    /// (scaled down), each with a cold block that writes its id.
    fn image(natives: &[Native], heads: &[(&str, usize, &[u8])], long_js: bool) -> Vec<u8> {
        let mut image = vec![0xccu8; 0x4000];
        for n in natives {
            // push rsi ; push rdi ; push rbx ; sub rsp, 30h ; cmp dword [rcx+10h], 0 ; mov rsi, rcx ; js cold
            let mut code = vec![0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xce];
            let cold = n.rva + if long_js { 0x100 } else { 0x40 };
            if long_js {
                let rel = (cold as i64 - (n.rva + code.len() + 6) as i64) as i32;
                code.extend([0x0f, 0x88]);
                code.extend(rel.to_le_bytes());
            } else {
                code.extend([0x78, (cold - (n.rva + code.len() + 2)) as u8]);
            }
            image[n.rva..n.rva + code.len()].copy_from_slice(&code);
            // lea rdx, [...] ; mov rcx, imm64 (the id) ; call ...
            let mut block = vec![0x48, 0x8d, 0x15, 0, 0, 0, 0, 0x48, 0xb9];
            block.extend(n.id.to_le_bytes());
            image[cold..cold + block.len()].copy_from_slice(&block);
        }
        for (_, at, bytes) in heads {
            image[*at..*at + bytes.len()].copy_from_slice(bytes);
        }
        image
    }

    fn reader(image: &[u8]) -> impl Fn(usize, usize) -> Option<Vec<u8>> + '_ {
        move |at, len| image.get(at..at.checked_add(len)?).map(<[u8]>::to_vec)
    }

    const MADE_UP: [Native; 3] = [
        Native { name: "ONE", id: 0x1111_2222_3333_4444, rva: 0x200 },
        Native { name: "TWO", id: 0xdead_beef_0bad_f00d, rva: 0x800 },
        Native { name: "THREE", id: 0x0123_4567_89ab_cdef, rva: 0x1000 },
    ];

    #[test]
    fn handlers_are_known_by_the_id_their_cold_block_writes() {
        let heads: [(&str, usize, &[u8]); 1] = [("helper", 0x3000, &PIN_HEAD)];
        for long_js in [false, true] {
            let image = image(&MADE_UP, &heads, long_js);
            let read = reader(&image);
            for n in &MADE_UP {
                assert_eq!(handler_id(&read, n.rva), Some(n.id));
            }
            assert_eq!(check(&read, &MADE_UP, &heads), Ok(()));
            // Not a handler: no argument count check there.
            assert_eq!(handler_id(&read, 0x2000), None);
        }
    }

    #[test]
    fn one_handler_or_head_that_differs_refuses_the_route_naming_it() {
        let heads: [(&str, usize, &[u8]); 1] = [("helper", 0x3000, &PIN_HEAD)];
        let good = image(&MADE_UP, &heads, false);
        // Another id at TWO's cold block.
        let mut other = good.clone();
        other[0x800 + 0x40 + 9] ^= 0xff;
        let why = check(&reader(&other), &MADE_UP, &heads).unwrap_err();
        assert!(why.starts_with("TWO at title+0x800 writes id "), "{why}");
        // THREE moved away (its offset holds filler).
        let mut moved = good.clone();
        moved[0x1000..0x1010].fill(0xcc);
        let why = check(&reader(&moved), &MADE_UP, &heads).unwrap_err();
        assert!(why.starts_with("THREE at title+0x1000 is not a native handler"), "{why}");
        // A cold block outside the image.
        let short = &good[..0x1000 + 0x50];
        let why = check(&reader(short), &MADE_UP, &heads).unwrap_err();
        assert!(why.contains("title+0x1000"), "{why}");
        // A head changed (hooked already: a jump over it).
        let mut hooked = good.clone();
        hooked[0x3000] = 0xe9;
        let why = check(&reader(&hooked), &MADE_UP, &heads).unwrap_err();
        assert!(why.starts_with("helper at title+0x3000 does not begin"), "{why}");
    }

    #[test]
    fn the_layout_is_the_one_of_1_0_2_1() {
        // PLAYER_PED_ID first: its trampoline is called for it.
        assert_eq!(NATIVES[0].name, "PLAYER_PED_ID");
        assert_eq!(DETOUR[0].at, NATIVES[0].rva);
        assert_eq!(HEADS[0].1, NATIVES[0].rva);
        // The moved bytes end where an instruction ends (push, push, push,
        // sub rsp imm8) and the head checks the argument count after them.
        let mut ends = vec![0];
        for l in [1, 1, 1, 4, 4, 3] {
            ends.push(ends.last().unwrap() + l);
        }
        assert!(ends.contains(&PLAYER_PED_ID_MOVED) && PLAYER_PED_ID_MOVED >= 5);
        assert_eq!(*ends.last().unwrap(), PLAYER_PED_ID_HEAD.len());
        assert_eq!(&PLAYER_PED_ID_HEAD[7..11], &[0x83, 0x79, 0x10, 0x00]);
        let names: std::collections::HashSet<&str> = NATIVES.iter().map(|n| n.name).collect();
        let ids: std::collections::HashSet<u64> = NATIVES.iter().map(|n| n.id).collect();
        let rvas: std::collections::HashSet<usize> = NATIVES.iter().map(|n| n.rva).collect();
        assert_eq!((names.len(), ids.len(), rvas.len()), (NATIVES.len(), NATIVES.len(), NATIVES.len()));
    }

    #[test]
    fn a_fault_in_a_guarded_call_comes_back_as_its_code() {
        extern "system" fn load(at: usize, add: usize) -> usize {
            // SAFETY: none: the test reads an unmapped address on purpose,
            // under the guard.
            unsafe { (at as *const usize).read_volatile() + add }
        }
        let x = 40usize;
        // SAFETY: `load` takes two integers; `x` is readable.
        assert_eq!(unsafe { guarded(load as *const () as usize, &x as *const usize as usize, 2) }, Ok(42));
        for _ in 0..3 {
            // SAFETY: as above; the fault is the guard's to take.
            assert_eq!(unsafe { guarded(load as *const () as usize, 0x10, 0) }, Err(Fault(0xc000_0005)));
            assert_ne!(FAULT_AT.load(Ordering::Relaxed), 0);
        }
        // SAFETY: as above.
        assert_eq!(unsafe { guarded(load as *const () as usize, &x as *const usize as usize, 0) }, Ok(40));
    }

    #[test]
    fn filetimes_become_unix_seconds() {
        // 2000-01-01 00:00:00 UTC.
        assert!((filetime_unix_seconds(125_911_584_000_000_000) - 946_684_800.0).abs() < 1e-3);
        assert!(process_seconds() >= 0.0);
    }
}
