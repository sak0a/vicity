//! Scripted pad input, for runs nobody is at the PC for
//! (`docs/input-scripts.md`). All off unless one of these is set:
//!
//! - `VICTORY_INPUT_RECORD=<file>`: writes the pad the title is given, one
//!   line per change (phase, ms, buttons, triggers, sticks), flushed per line.
//! - `VICTORY_INPUT_PLAY=<file>`: plays such a file back, by time.
//! - `VICTORY_INPUT_SCRIPT=<file or inline>`: a hand-written timed script
//!   (`5: A`, `12-15: LS=0,1`, `[play]`), played the same way.
//! - `VICTORY_INPUT_AUTOADVANCE=<button>[,<period s>]`: taps the button every
//!   period (3 s) in the menu phase, to get through the boot and title
//!   screens; it stops once the play phase starts.
//!
//! Times run on two clocks, as loading takes longer some runs than others:
//! "menu" from the title's first present, "play" from when the title has
//! drawn its world for a while ([`PhaseClock`]). Played input is merged with
//! the real pad and keyboard as a second pad would be; `F12` stops all of it
//! for the rest of the run (recording goes on). While the overlay's menu has
//! the input the title gets none of it either.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    A, B, DOWN, KeyState, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y, merged,
};

/// How long a press at one time (`5: A`, the auto-advance) is held: long
/// enough for a frame to see it at the 5 fps of some loading screens.
pub(super) const TAP_MS: u64 = 300;
/// `F12` stops the scripted input and gives the pad back.
const STOP_KEY: u8 = 0x7B;
/// The play clock: draws a frame from which a frame is the title's world (as
/// the startup card's), over windows this long, lasting this long.
const WORLD_DRAWS: u64 = 1000;
const WINDOW_MS: u64 = 500;
const WORLD_FOR_MS: u64 = 2000;
const ADVANCE_PERIOD_MS: u64 = 3000;

/// Set by [`mark_play`]: the play clock starts at the next poll.
static PLAY_MARKED: AtomicBool = AtomicBool::new(false);

/// Starts the play clock now if it has not started (a hook that knows
/// better than the draw count when gameplay starts).
pub(super) fn mark_play() {
    PLAY_MARKED.store(true, Ordering::Relaxed);
}

/// Set once the play clock has started (with its log line).
static PLAY_STARTED: AtomicBool = AtomicBool::new(false);

/// Whether the play clock has started.
pub(super) fn play_started() -> bool {
    PLAY_STARTED.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Menu,
    Play,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Menu => "menu",
            Phase::Play => "play",
        }
    }

    fn parse(s: &str) -> Option<Phase> {
        if s.eq_ignore_ascii_case("menu") {
            Some(Phase::Menu)
        } else if s.eq_ignore_ascii_case("play") {
            Some(Phase::Play)
        } else {
            None
        }
    }
}

/// What the clocks are read from: our time, the title's presents, the draws
/// run on the host and the work recorded but not run there (draws, mesh
/// dispatches and dispatches without a host pipeline yet), all so far.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Signals {
    pub ms: u64,
    pub presents: u64,
    pub drawn: u64,
    pub dropped: u64,
}

/// The two clocks. "menu" starts at the first present seen; "play" once the
/// draws a frame, less the work dropped a frame, stayed at or above
/// `world_draws` for [`WORLD_FOR_MS`], or when [`PhaseClock::start_play`]
/// says so. Play never goes back to menu. (The draws counted are those the
/// host ran; a frame whose pipelines are still being made drops about as
/// much as it draws, and is not the world yet.)
#[derive(Debug)]
pub(super) struct PhaseClock {
    world_draws: u64,
    menu_at: Option<u64>,
    play_at: Option<u64>,
    /// Where the current window began: ms, presents, draws, dropped.
    window: Option<(u64, u64, u64, u64)>,
    world_since: Option<u64>,
}

impl PhaseClock {
    pub(super) fn new(world_draws: u64) -> PhaseClock {
        PhaseClock { world_draws, menu_at: None, play_at: None, window: None, world_since: None }
    }

    /// The phase and the ms into it; `None` before the first present.
    pub(super) fn observe(&mut self, s: Signals) -> Option<(Phase, u64)> {
        if self.menu_at.is_none() && s.presents > 0 {
            self.menu_at = Some(s.ms);
        }
        if self.menu_at.is_some() && self.play_at.is_none() {
            self.watch_world(s);
        }
        match (self.menu_at, self.play_at) {
            (_, Some(play)) => Some((Phase::Play, s.ms.saturating_sub(play))),
            (Some(menu), None) => Some((Phase::Menu, s.ms.saturating_sub(menu))),
            (None, None) => None,
        }
    }

    pub(super) fn start_play(&mut self, ms: u64) {
        if self.play_at.is_none() {
            self.menu_at.get_or_insert(ms);
            self.play_at = Some(ms);
        }
    }

    fn watch_world(&mut self, s: Signals) {
        let Some((at, presents, drawn, dropped)) = self.window else {
            self.window = Some((s.ms, s.presents, s.drawn, s.dropped));
            return;
        };
        if s.ms < at + WINDOW_MS {
            return;
        }
        let frames = s.presents.saturating_sub(presents);
        let net = s.drawn.saturating_sub(drawn).saturating_sub(s.dropped.saturating_sub(dropped));
        // A window without a present (a stall) neither starts nor breaks it.
        match net.checked_div(frames) {
            Some(per_frame) if per_frame >= self.world_draws => {
                self.world_since.get_or_insert(at);
            }
            Some(_) => self.world_since = None,
            None => {}
        }
        self.window = Some((s.ms, s.presents, s.drawn, s.dropped));
        if self.world_since.is_some_and(|since| s.ms >= since + WORLD_FOR_MS) {
            self.play_at = Some(s.ms);
        }
    }
}

/// Button names, as scripts and recordings write them.
const NAMES: [(u32, &str); 14] = [
    (A, "A"),
    (B, "B"),
    (X, "X"),
    (Y, "Y"),
    (MENU, "MENU"),
    (VIEW, "VIEW"),
    (UP, "UP"),
    (DOWN, "DOWN"),
    (LEFT, "LEFT"),
    (RIGHT, "RIGHT"),
    (LEFT_SHOULDER, "LB"),
    (RIGHT_SHOULDER, "RB"),
    (LEFT_STICK, "L3"),
    (RIGHT_STICK, "R3"),
];

fn button(name: &str) -> Option<u32> {
    let is = |n: &str| name.eq_ignore_ascii_case(n);
    if is("START") {
        return Some(MENU);
    }
    if is("BACK") || is("SELECT") {
        return Some(VIEW);
    }
    if let Some(hex) = name.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok();
    }
    NAMES.iter().find(|(_, n)| is(n)).map(|(bit, _)| *bit)
}

/// `A+LB`, or `-` for none.
fn parse_buttons(s: &str) -> Result<u32, String> {
    if s == "-" {
        return Ok(0);
    }
    s.split('+').try_fold(0, |all, name| Ok(all | button(name).ok_or_else(|| format!("unknown button {name:?}"))?))
}

fn write_buttons(out: &mut dyn Write, buttons: u32) -> std::io::Result<()> {
    if buttons == 0 {
        return out.write_all(b"-");
    }
    let mut first = true;
    let mut sep = |out: &mut dyn Write| -> std::io::Result<()> {
        if !std::mem::take(&mut first) {
            out.write_all(b"+")?;
        }
        Ok(())
    };
    for &(bit, name) in &NAMES {
        if buttons & bit != 0 {
            sep(out)?;
            out.write_all(name.as_bytes())?;
        }
    }
    let known = NAMES.iter().fold(0, |all, (bit, _)| all | bit);
    if buttons & !known != 0 {
        sep(out)?;
        write!(out, "0x{:x}", buttons & !known)?;
    }
    Ok(())
}

/// Pad states by time, per phase: each holds until the next; at rest before
/// the first.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Timeline {
    menu: Vec<(u64, PadState)>,
    play: Vec<(u64, PadState)>,
}

impl Timeline {
    fn list(&self, phase: Phase) -> &[(u64, PadState)] {
        match phase {
            Phase::Menu => &self.menu,
            Phase::Play => &self.play,
        }
    }

    pub(super) fn at(&self, phase: Phase, ms: u64) -> PadState {
        let list = self.list(phase);
        let i = list.partition_point(|e| e.0 <= ms);
        i.checked_sub(1).map_or_else(PadState::default, |i| list[i].1)
    }

    /// Whether `ms` into `phase` is past everything it holds.
    fn done(&self, phase: Phase, ms: u64) -> bool {
        match phase {
            Phase::Menu => self.play.is_empty() && self.menu.last().is_none_or(|e| ms > e.0),
            Phase::Play => self.play.last().is_none_or(|e| ms > e.0),
        }
    }

    fn lines(&self) -> (usize, usize) {
        (self.menu.len(), self.play.len())
    }
}

/// The first line of a recording.
const HEADER: &str = "# victory input recording 1: phase ms buttons lt rt lx ly rx ry";

/// A recording: `<menu|play> <ms> <buttons> <lt> <rt> <lx> <ly> <rx> <ry>`
/// per line, `#` comments.
pub(super) fn parse_recording(text: &str) -> Result<Timeline, String> {
    let mut timeline = Timeline::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let at = |e: String| format!("line {}: {e}", n + 1);
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [phase, ms, buttons, lt, rt, lx, ly, rx, ry] = fields[..] else {
            return Err(at(format!("expected 9 fields, found {}", fields.len())));
        };
        let phase = Phase::parse(phase).ok_or_else(|| at(format!("unknown phase {phase:?}")))?;
        let ms: u64 = ms.parse().map_err(|_| at(format!("bad time {ms:?}")))?;
        let f = |v: &str| v.parse::<f32>().ok().filter(|v| v.is_finite()).ok_or_else(|| at(format!("bad value {v:?}")));
        let pad = PadState {
            buttons: parse_buttons(buttons).map_err(at)?,
            left_trigger: f(lt)?,
            right_trigger: f(rt)?,
            left_x: f(lx)?,
            left_y: f(ly)?,
            right_x: f(rx)?,
            right_y: f(ry)?,
        };
        let list = match phase {
            Phase::Menu => &mut timeline.menu,
            Phase::Play => &mut timeline.play,
        };
        if list.last().is_some_and(|e| e.0 > ms) {
            return Err(at("time goes back".into()));
        }
        list.push((ms, pad));
    }
    if timeline.menu.is_empty() && timeline.play.is_empty() {
        return Err("no lines".into());
    }
    Ok(timeline)
}

fn seconds(s: &str) -> Result<u64, String> {
    let v: f64 = s.trim().parse().map_err(|_| format!("bad time {:?}", s.trim()))?;
    if !v.is_finite() || v < 0.0 {
        return Err(format!("bad time {:?}", s.trim()));
    }
    Ok((v * 1000.0).round() as u64)
}

/// `5` (a tap) or `12-15` (held), in seconds, as ms from and to.
fn parse_when(s: &str) -> Result<(u64, u64), String> {
    match s.split_once('-') {
        Some((from, to)) => {
            let (from, to) = (seconds(from)?, seconds(to)?);
            if to <= from {
                return Err(format!("{:?} ends before it begins", s.trim()));
            }
            Ok((from, to))
        }
        None => {
            let at = seconds(s)?;
            Ok((at, at + TAP_MS))
        }
    }
}

/// `A`, `A+B START`, `LT=1`, `LS=0,1` (sticks -1 to 1, up positive).
fn parse_actions(s: &str) -> Result<PadState, String> {
    let mut pad = PadState::default();
    let mut any = false;
    for token in s.split(|c: char| c.is_whitespace() || c == '+').filter(|t| !t.is_empty()) {
        any = true;
        let Some((name, value)) = token.split_once('=') else {
            pad.buttons |= button(token).ok_or_else(|| format!("unknown button {token:?}"))?;
            continue;
        };
        let number = |v: &str, lo: f32| {
            v.trim().parse::<f32>().ok().filter(|v| (lo..=1.0).contains(v)).ok_or_else(|| format!("bad value in {token:?}"))
        };
        let stick = |v: &str| {
            let (x, y) = v.split_once(',').ok_or_else(|| format!("{token:?}: a stick takes x,y"))?;
            Ok::<_, String>((number(x, -1.0)?, number(y, -1.0)?))
        };
        let name = name.trim();
        let is = |n: &str| name.eq_ignore_ascii_case(n);
        if is("LT") {
            pad.left_trigger = number(value, 0.0)?;
        } else if is("RT") {
            pad.right_trigger = number(value, 0.0)?;
        } else if is("LS") {
            (pad.left_x, pad.left_y) = stick(value)?;
        } else if is("RS") {
            (pad.right_x, pad.right_y) = stick(value)?;
        } else {
            return Err(format!("unknown control {name:?}"));
        }
    }
    if !any {
        return Err("nothing to press".into());
    }
    Ok(pad)
}

/// Change points of overlapping `(from, to, pad)` entries, merged as two
/// pads would be.
fn change_points(entries: &[(u64, u64, PadState)]) -> Vec<(u64, PadState)> {
    let mut cuts: Vec<u64> = entries.iter().flat_map(|e| [e.0, e.1]).collect();
    cuts.sort_unstable();
    cuts.dedup();
    let mut out: Vec<(u64, PadState)> = Vec::new();
    for t in cuts {
        let pad = entries
            .iter()
            .filter(|e| e.0 <= t && t < e.1)
            .fold(PadState::default(), |all, e| merged(all, e.2));
        if out.last().map_or(pad != PadState::default(), |last| last.1 != pad) {
            out.push((t, pad));
        }
    }
    out
}

/// A timed script: entries `<when>: <what>` on lines or between `;`,
/// `[menu]`/`[play]` choosing the clock of those after it (menu first),
/// `#` comments.
pub(super) fn parse_script(text: &str) -> Result<Timeline, String> {
    let mut phase = Phase::Menu;
    let (mut menu, mut play) = (Vec::new(), Vec::new());
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("");
        for entry in line.split(';').map(str::trim).filter(|e| !e.is_empty()) {
            let at = |e: String| format!("line {}: {e}", n + 1);
            if let Some(name) = entry.strip_prefix('[').and_then(|e| e.strip_suffix(']')) {
                phase = Phase::parse(name.trim()).ok_or_else(|| at(format!("unknown phase {name:?}")))?;
                continue;
            }
            let (when, what) = entry.split_once(':').ok_or_else(|| at(format!("{entry:?}: expected <seconds>: <buttons>")))?;
            let (from, to) = parse_when(when).map_err(at)?;
            let pad = parse_actions(what).map_err(at)?;
            match phase {
                Phase::Menu => menu.push((from, to, pad)),
                Phase::Play => play.push((from, to, pad)),
            }
        }
    }
    if menu.is_empty() && play.is_empty() {
        return Err("no entries".into());
    }
    Ok(Timeline { menu: change_points(&menu), play: change_points(&play) })
}

/// Taps buttons every period of the menu phase.
#[derive(Debug, PartialEq)]
pub(super) struct AutoAdvance {
    buttons: u32,
    period_ms: u64,
}

impl AutoAdvance {
    /// `A`, `START,2.5`, `A+B,4`: the period at least a second.
    pub(super) fn parse(s: &str) -> Result<AutoAdvance, String> {
        let (buttons, period) = match s.split_once(',') {
            Some((b, p)) => (b, seconds(p)?),
            None => (s, ADVANCE_PERIOD_MS),
        };
        let buttons = parse_buttons(buttons.trim())?;
        if buttons == 0 {
            return Err("no button".into());
        }
        Ok(AutoAdvance { buttons, period_ms: period.max(1000) })
    }

    /// The pad `menu_ms` into the menu phase: pressed for [`TAP_MS`] at each
    /// whole period.
    pub(super) fn at(&self, menu_ms: u64) -> PadState {
        let pressed = menu_ms >= self.period_ms && menu_ms % self.period_ms < TAP_MS;
        PadState { buttons: if pressed { self.buttons } else { 0 }, ..Default::default() }
    }
}

/// Writes a line per change of what the title is given.
pub(super) struct Recorder {
    out: Box<dyn Write + Send>,
    last: Option<(Phase, PadState)>,
    failed: bool,
}

impl Recorder {
    pub(super) fn new(mut out: Box<dyn Write + Send>) -> std::io::Result<Recorder> {
        writeln!(out, "{HEADER}")?;
        out.flush()?;
        Ok(Recorder { out, last: None, failed: false })
    }

    fn observe(&mut self, phase: Phase, ms: u64, pad: PadState) {
        if self.failed || self.last == Some((phase, pad)) {
            return;
        }
        self.last = Some((phase, pad));
        if let Err(error) = write_line(&mut *self.out, phase, ms, pad) {
            tracing::warn!(%error, "input: the recording could not be written; it stops (VICTORY_INPUT_RECORD)");
            self.failed = true;
        }
    }
}

/// A recording's line, flushed: a crash loses at most the line being
/// written.
fn write_line(out: &mut dyn Write, phase: Phase, ms: u64, pad: PadState) -> std::io::Result<()> {
    write!(out, "{} {ms} ", phase.name())?;
    write_buttons(out, pad.buttons)?;
    writeln!(
        out,
        " {} {} {} {} {} {}",
        pad.left_trigger, pad.right_trigger, pad.left_x, pad.left_y, pad.right_x, pad.right_y
    )?;
    out.flush()
}

/// Bytes written, shared with a test.
#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct SharedBuf(pub std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl SharedBuf {
    pub(super) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A recording or script being played.
pub(super) struct Playback {
    what: &'static str,
    timeline: Timeline,
    done: bool,
}

impl Playback {
    pub(super) fn new(what: &'static str, timeline: Timeline) -> Playback {
        Playback { what, timeline, done: false }
    }
}

/// All of it, run by the hub's poll.
pub(super) struct Driver {
    signals: Box<dyn FnMut() -> Signals + Send>,
    clock: PhaseClock,
    phase: Option<Phase>,
    playback: Vec<Playback>,
    advance: Option<AutoAdvance>,
    recorder: Option<Recorder>,
    stopped: bool,
    /// Live camera motion would bypass the input delivered by this poll.
    pub(super) driving: bool,
}

impl Driver {
    pub(super) fn new(
        signals: Box<dyn FnMut() -> Signals + Send>,
        world_draws: u64,
        playback: Vec<Playback>,
        advance: Option<AutoAdvance>,
        recorder: Option<Recorder>,
    ) -> Driver {
        Driver {
            signals, clock: PhaseClock::new(world_draws), phase: None, playback,
            advance, recorder, stopped: false, driving: false,
        }
    }

    /// The pad the title is given, from `real` (host pads and the keyboard's
    /// stand-in merged): with what plays merged in, and recorded.
    pub(super) fn step(&mut self, real: PadState, keys: &[KeyState], captured: bool) -> PadState {
        let s = (self.signals)();
        if PLAY_MARKED.load(Ordering::Relaxed) {
            self.clock.start_play(s.ms);
        }
        let now = self.clock.observe(s);
        let phase = now.map(|n| n.0);
        if phase != self.phase {
            self.phase = phase;
            if phase == Some(Phase::Play) {
                PLAY_STARTED.store(true, Ordering::Relaxed);
            }
            match phase {
                Some(Phase::Menu) => tracing::info!(presents = s.presents, "input: the menu clock starts (the title presented)"),
                Some(Phase::Play) => tracing::info!(
                    menu_s = format_args!("{:.1}", self.clock.play_at.zip(self.clock.menu_at).map_or(0, |(p, m)| p - m) as f64 / 1e3),
                    world_draws = self.clock.world_draws,
                    "input: the play clock starts (the title has drawn its world for a while: draws run on the host less the work \
                     dropped without a host pipeline, a frame, at world_draws or more for 2 s; or it was marked)"
                ),
                None => {}
            }
        }
        if !self.stopped && keys.iter().any(|k| k.virtual_key == STOP_KEY) {
            self.stopped = true;
            tracing::info!("input: scripted input stopped (F12); the pad is yours");
        }
        // Recordings contain pad state only. Camera deltas would be lost.
        self.driving = self.recorder.as_ref().is_some_and(|r| !r.failed);
        let mut pad = real;
        if let Some((phase, ms)) = now
            && !self.stopped
            && !captured
        {
            for p in &mut self.playback {
                let sample = p.timeline.at(phase, ms);
                // A recording may end with a held input. The merge continues
                // delivering that state even after the last timestamp.
                self.driving |= !p.timeline.done(phase, ms) || sample != PadState::default();
                pad = merged(pad, sample);
                if !p.done && p.timeline.done(phase, ms) {
                    p.done = true;
                    tracing::info!(what = p.what, phase = phase.name(), ms, "input: played to its last line");
                }
            }
            if phase == Phase::Menu
                && let Some(advance) = &self.advance
            {
                self.driving = true;
                pad = merged(pad, advance.at(ms));
            }
        }
        if let Some(recorder) = &mut self.recorder
            && let Some((phase, ms)) = now
        {
            recorder.observe(phase, ms, pad);
        }
        pad
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// The driver the switches ask for; `None` (nothing changes) without any.
pub(super) fn from_env(signals: fn() -> Signals) -> Option<Driver> {
    // Recording: `VICTORY_INPUT_RECORD=<file>` (created, or replaced; outside
    // the source tree, docs/asset-policy.md).
    let recorder = var("VICTORY_INPUT_RECORD").and_then(|file| {
        let path = Path::new(&file);
        if let Err(error) = victory_core::ensure_outside_repo(path) {
            tracing::warn!(%error, "VICTORY_INPUT_RECORD: not recording");
            return None;
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(dir);
        }
        let made = std::fs::File::create(path)
            .and_then(|f| Recorder::new(Box::new(std::io::BufWriter::new(f))));
        match made {
            Ok(r) => {
                tracing::info!(file, "input: recording the pad the title is given (VICTORY_INPUT_RECORD)");
                Some(r)
            }
            Err(error) => {
                tracing::warn!(%error, file, "VICTORY_INPUT_RECORD: not recording");
                None
            }
        }
    });
    let mut playback = Vec::new();
    // Replay: `VICTORY_INPUT_PLAY=<file>`, a recording.
    if let Some(file) = var("VICTORY_INPUT_PLAY") {
        match std::fs::read_to_string(&file).map_err(|e| e.to_string()).and_then(|t| parse_recording(&t)) {
            Ok(t) => {
                let (menu, play) = t.lines();
                tracing::info!(file, menu, play, "input: replaying (VICTORY_INPUT_PLAY); F12 stops it");
                playback.push(Playback::new("VICTORY_INPUT_PLAY", t));
            }
            Err(error) => tracing::warn!(%error, file, "VICTORY_INPUT_PLAY: not replaying"),
        }
    }
    // Script: `VICTORY_INPUT_SCRIPT=<file>` if there is such a file, else
    // the script itself (`5: A; 12-15: LS=0,1; [play]; 3: START`).
    if let Some(script) = var("VICTORY_INPUT_SCRIPT") {
        let file = Path::new(&script).is_file();
        let text = if file { std::fs::read_to_string(&script).map_err(|e| e.to_string()) } else { Ok(script.clone()) };
        match text.and_then(|t| parse_script(&t)) {
            Ok(t) => {
                let (menu, play) = t.lines();
                tracing::info!(script, file, menu, play, "input: playing a script (VICTORY_INPUT_SCRIPT); F12 stops it");
                playback.push(Playback::new("VICTORY_INPUT_SCRIPT", t));
            }
            Err(error) => tracing::warn!(%error, script, "VICTORY_INPUT_SCRIPT: not played"),
        }
    }
    // Auto-advance: `VICTORY_INPUT_AUTOADVANCE=<button>[,<period s>]`.
    let advance = var("VICTORY_INPUT_AUTOADVANCE").and_then(|v| match AutoAdvance::parse(&v) {
        Ok(a) => {
            tracing::info!(buttons = v, "input: tapping until the play clock starts (VICTORY_INPUT_AUTOADVANCE); F12 stops it");
            Some(a)
        }
        Err(error) => {
            tracing::warn!(%error, value = v, "VICTORY_INPUT_AUTOADVANCE: ignored");
            None
        }
    });
    if recorder.is_none() && playback.is_empty() && advance.is_none() {
        return None;
    }
    // `VICTORY_INPUT_PLAY_DRAWS`: draws a frame from which the play clock
    // takes a frame for gameplay (default 1000, as the startup card).
    let world_draws = var("VICTORY_INPUT_PLAY_DRAWS").and_then(|v| v.parse().ok()).unwrap_or(WORLD_DRAWS);
    Some(Driver::new(Box::new(signals), world_draws, playback, advance, recorder))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(buttons: u32) -> PadState {
        PadState { buttons, ..Default::default() }
    }

    #[test]
    fn final_held_state_keeps_map_input_suppressed_until_stop() {
        let held = PadState { buttons: A, ..Default::default() };
        for final_pad in [held, PadState::default()] {
            let lines = vec![(0, held), (5, final_pad)];
            let timeline = Timeline { menu: lines.clone(), play: lines };
            let mut ms = 0;
            let signals = Box::new(move || {
                let s = Signals { ms, presents: 1, drawn: 0, dropped: 0 };
                ms += 10;
                s
            });
            let mut driver = Driver::new(signals, 1000, vec![Playback::new("test", timeline)], None, None);
            driver.clock.start_play(0);
            assert_eq!(driver.step(PadState::default(), &[], false), held);
            assert!(driver.driving);
            assert_eq!(driver.step(PadState::default(), &[], false), final_pad);
            assert_eq!(driver.driving, final_pad == held);
            let stop = KeyState { virtual_key: STOP_KEY, ..Default::default() };
            assert_eq!(driver.step(PadState::default(), &[stop], false), PadState::default());
            assert!(!driver.driving);
        }
    }

    #[test]
    fn scripts_parse_into_change_points() {
        let t = parse_script("5.0: A\n12-15: LS=0,1  # forward\n20: START; 13-14: B+X RT=0.5\n[play]\n0.5-1: RS=-1,0.25 L3").unwrap();
        let fwd = PadState { left_y: 1.0, ..Default::default() };
        let both = PadState { buttons: B | X, right_trigger: 0.5, left_y: 1.0, ..Default::default() };
        assert_eq!(
            t.menu,
            [
                (5000, pad(A)),
                (5300, PadState::default()),
                (12000, fwd),
                (13000, both),
                (14000, fwd),
                (15000, PadState::default()),
                (20000, pad(MENU)),
                (20300, PadState::default()),
            ]
        );
        let rs = PadState { buttons: LEFT_STICK, right_x: -1.0, right_y: 0.25, ..Default::default() };
        assert_eq!(t.play, [(500, rs), (1000, PadState::default())]);
        // One line or many are the same.
        assert_eq!(parse_script("5: a; [PLAY]; 0.5-1: L3 RS=-1,0.25").unwrap().play, t.play);

        for bad in ["", "# nothing", "5 A", "5: Z", "5: LS=2,0", "5: LT=-1", "3-2: A", "x: A", "[later]", "5:", "5: LS=1"] {
            assert!(parse_script(bad).is_err(), "{bad:?} should not parse");
        }
        assert!(parse_script("1: A\n2: nope").unwrap_err().starts_with("line 2"));
    }

    #[test]
    fn the_state_at_a_time_holds_until_the_next_change() {
        let t = parse_script("1-2: A; [play]; 0-1: B").unwrap();
        assert_eq!(t.at(Phase::Menu, 0), PadState::default());
        assert_eq!(t.at(Phase::Menu, 1000), pad(A));
        assert_eq!(t.at(Phase::Menu, 1999), pad(A));
        assert_eq!(t.at(Phase::Menu, 2000), PadState::default());
        assert_eq!(t.at(Phase::Play, 0), pad(B));
        assert_eq!(t.at(Phase::Play, 99_999), PadState::default());
        assert!(!t.done(Phase::Menu, 99_999), "the play part is still to come");
        assert!(!t.done(Phase::Play, 1000) && t.done(Phase::Play, 1001));
    }

    #[test]
    fn the_play_clock_starts_once_the_world_is_drawn_for_a_while() {
        let mut clock = PhaseClock::new(1000);
        let mut s = Signals::default();
        // Before the first present: no phase.
        assert_eq!(clock.observe(s), None);
        s = Signals { ms: 100, presents: 1, drawn: 10, dropped: 0 };
        assert_eq!(clock.observe(s), Some((Phase::Menu, 0)));
        // Menus: 50 draws a frame, 30 frames a second, for 10 s.
        let step = |clock: &mut PhaseClock, s: &mut Signals, ms: u64, draws: u64| {
            let mut last = None;
            for _ in 0..ms / 100 {
                s.ms += 100;
                s.presents += 3;
                s.drawn += 3 * draws;
                last = clock.observe(*s);
            }
            last
        };
        assert_eq!(step(&mut clock, &mut s, 10_000, 50), Some((Phase::Menu, 10_000)));
        // A moment of the world (1.5 s), then menus again: still menu.
        step(&mut clock, &mut s, 1500, 2000);
        assert_eq!(step(&mut clock, &mut s, 1000, 50).unwrap().0, Phase::Menu);
        // A stall without presents does not break a world being drawn.
        step(&mut clock, &mut s, 1000, 2000);
        for _ in 0..5 {
            s.ms += 100;
            assert_eq!(clock.observe(s).unwrap().0, Phase::Menu);
        }
        // The stall counts: 2 s from the first window of the world.
        assert_eq!(step(&mut clock, &mut s, 500, 2000), Some((Phase::Play, 0)));
        assert_eq!(step(&mut clock, &mut s, 1000, 2000), Some((Phase::Play, 1000)));
        // It never goes back.
        assert_eq!(step(&mut clock, &mut s, 5000, 0).unwrap().0, Phase::Play);

        // Marked: play at once, menu too if not yet.
        let mut clock = PhaseClock::new(1000);
        clock.start_play(500);
        assert_eq!(clock.observe(Signals { ms: 700, ..Default::default() }), Some((Phase::Play, 200)));

        // Pipelines still being made: 1,920 draws run a frame beside 1,919
        // dropped (a real frame line's numbers) is not the world, however
        // long; the same draws with few dropped is.
        let mut clock = PhaseClock::new(1000);
        let mut s = Signals { ms: 100, presents: 1, ..Default::default() };
        clock.observe(s);
        for _ in 0..100 {
            s.ms += 100;
            s.presents += 3;
            s.drawn += 3 * 1920;
            s.dropped += 3 * 1919;
            assert_eq!(clock.observe(s).unwrap().0, Phase::Menu);
        }
        for _ in 0..30 {
            s.ms += 100;
            s.presents += 3;
            s.drawn += 3 * 1920;
            s.dropped += 3 * 20;
            clock.observe(s);
        }
        assert_eq!(clock.observe(s).unwrap().0, Phase::Play);
    }

    #[test]
    fn auto_advance_taps_each_period() {
        let a = AutoAdvance::parse("start,2").unwrap();
        assert_eq!(a, AutoAdvance { buttons: MENU, period_ms: 2000 });
        assert_eq!(AutoAdvance::parse("A").unwrap().period_ms, ADVANCE_PERIOD_MS);
        assert_eq!(AutoAdvance::parse("A+B,0.1").unwrap(), AutoAdvance { buttons: A | B, period_ms: 1000 });
        assert!(AutoAdvance::parse("Q").is_err() && AutoAdvance::parse("-").is_err() && AutoAdvance::parse("A,x").is_err());
        assert_eq!(a.at(0), PadState::default());
        assert_eq!(a.at(2000), pad(MENU));
        assert_eq!(a.at(2299), pad(MENU));
        assert_eq!(a.at(2300), PadState::default());
        assert_eq!(a.at(4100), pad(MENU));
    }

    #[test]
    fn recordings_write_and_read_back_exactly() {
        let lines = [
            (Phase::Menu, 0, PadState::default()),
            (Phase::Menu, 16, PadState { buttons: A | RIGHT_STICK | 0x10_0000, left_trigger: 0.3372549, ..Default::default() }),
            (Phase::Play, 0, PadState { left_x: -1.0, left_y: 0.50001526, right_x: -3.0518e-5, right_y: 1.0, right_trigger: 1.0, left_trigger: 0.0, buttons: 0 }),
        ];
        let buf = SharedBuf::default();
        let mut r = Recorder::new(Box::new(buf.clone())).unwrap();
        for (phase, ms, p) in lines {
            r.observe(phase, ms, p);
            r.observe(phase, ms + 1, p); // no change, no line
        }
        let text = buf.text();
        assert!(text.starts_with(HEADER));
        assert!(text.contains("\nmenu 16 A+R3+0x100000 0.3372549 0 0 0 0 0\n"), "{text}");
        let t = parse_recording(&text).unwrap();
        assert_eq!(t.menu, [(0, lines[0].2), (16, lines[1].2)]);
        assert_eq!(t.play, [(0, lines[2].2)]);
        for bad in ["", "menu 0 A 0 0 0 0 0", "later 0 - 0 0 0 0 0 0", "menu 5 - 0 0 0 0 0 0\nmenu 4 - 0 0 0 0 0 0", "menu 0 - nan 0 0 0 0 0"] {
            assert!(parse_recording(bad).is_err(), "{bad:?} should not parse");
        }
    }
}
