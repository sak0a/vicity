//! `victory gate-report`: one run's log read into a summary and a verdict.
//!
//! Pure: text in, [`Summary`] out. The lines it reads are the runtime's own
//! (their wording is quoted from the code that writes them, see each
//! constant), `play.ps1`'s exit line and the `gate.ps1:` lines
//! `scripts/gate.ps1` appends after a run (docs/gate.md).

use std::collections::BTreeMap;

use super::json::Json;

/// Seconds in gameplay a run needs to pass (`--min-play-s`).
pub const MIN_PLAY_S: f64 = 300.0;
/// The longest a run may go without a frame line in gameplay (`--max-gap-s`).
/// The runtime writes one every ~5 s while frames are presented.
pub const MAX_FRAME_GAP_S: f64 = 10.0;
/// Without the scripted-input play clock, gameplay starts with the first
/// [`SUSTAINED_WINDOWS`] frame lines in a row at [`SUSTAINED_DRAWS`] or more
/// draws a frame less the work dropped a frame (the line's "N draws/frame,
/// dropped M without a host pipeline": draws the host ran, and draws and
/// dispatches it could not run yet). The play clock's own test is the same
/// for 2 s; the boot screens and menus draw tens, and a frame whose
/// pipelines are still being made drops about as much as it draws.
pub const SUSTAINED_DRAWS: f64 = 1000.0;
pub const SUSTAINED_WINDOWS: usize = 3;
/// The pacing line's frames over these (ms), and the intervals whose longest
/// frame was over each (docs/gate.md).
pub const LONG_FRAME_MS: [f64; 3] = [33.3, 50.0, 100.0];
/// "Under 30 fps": a run capped at 30 measures 29.7 to 30.0 in a window, so
/// a window counts as under 30 below this.
pub const UNDER_30_FPS: f64 = 29.5;
pub const UNDER_25_FPS: f64 = 25.0;
/// The summary's format, for `gate-compare`.
pub const SCHEMA: &str = "victory-gate-summary/1";

/// Settings that name a run's own output files: they differ from run to run
/// and say nothing about what was measured. (The input played is compared by
/// the hash gate.ps1 records of it, not by its path.)
pub const PER_RUN_SETTINGS: &[&str] =
    &["VICTORY_LOG_FILE", "VICTORY_DSTORAGE_LOG", "VICTORY_INPUT_RECORD", "VICTORY_INPUT_PLAY", "VICTORY_INPUT_SCRIPT"];
/// The frame cap's setting (play.ps1 and gate.ps1 `-FrameCap`).
pub const FRAME_CAP_SETTING: &str = "VICTORY_FRAME_INTERVAL_MS";

/// Where the verdict's lines are drawn (each has a CLI override).
#[derive(Clone, Debug)]
pub struct Thresholds {
    pub min_play_s: f64,
    pub min_p5_fps: Option<f64>,
    pub skip_s: f64,
    pub max_gap_s: f64,
    /// FAIL a run whose end the gate did not ask for.
    pub require_gate_stop: bool,
    /// FAIL a run the gate's memory stop ended.
    pub fail_on_memory_stop: bool,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            min_play_s: MIN_PLAY_S,
            min_p5_fps: None,
            skip_s: 0.0,
            max_gap_s: MAX_FRAME_GAP_S,
            require_gate_stop: true,
            fail_on_memory_stop: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    Error,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Error => "ERROR",
        }
    }

    /// The process exit code `gate-report` ends with (1 is left to errors
    /// of the command itself: a log that cannot be read).
    pub fn exit_code(self) -> i32 {
        match self {
            Verdict::Pass => 0,
            Verdict::Fail => 2,
            Verdict::Error => 3,
        }
    }
}

/// One `victory_gpu::host` frame line (every ~5 s).
#[derive(Clone, Copy, Debug)]
struct Frame {
    t: f64,
    fps: f64,
    ms: f64,
    prep: f64,
    gpu: f64,
    /// Draws the host ran, a frame.
    draws: f64,
    /// Draws, mesh dispatches and dispatches it dropped (no host pipeline).
    dropped: f64,
}

impl Frame {
    /// What gameplay is found by: draws less the work dropped.
    fn net_draws(&self) -> f64 {
        self.draws - self.dropped
    }
}

/// One `victory_gpu::pace` line (every ~5 s, all its frames).
#[derive(Clone, Copy, Debug)]
struct Pace {
    t: f64,
    frames: f64,
    p90: f64,
    longest: f64,
    /// Frames over each of [`LONG_FRAME_MS`].
    over: [f64; 3],
}

/// Counts of the events that matter, by kind.
#[derive(Clone, Debug, Default)]
pub struct Events {
    pub device_loss: u64,
    pub panic: u64,
    pub crash: u64,
    pub out_of_memory: u64,
    pub hang_dump: u64,
    pub dispatch_dropped: u64,
    pub textures_wait_card_full: u64,
    /// The runtime's "no host D3D12 device" warnings.
    pub no_host_device: u64,
}

/// What the log says of the adapter the run rendered on.
#[derive(Clone, Debug, Default)]
pub struct AdapterSeen {
    /// From the runtime's `host D3D12 adapter adapter="..."` line.
    pub name: Option<String>,
    pub vram_mb: Option<f64>,
    /// The adapter that owns the desktop's primary output (the runtime's
    /// "presenting ..." line).
    pub primary_output_adapter: Option<String>,
    /// Whether the frames went across adapters to be shown.
    pub across: Option<bool>,
}

/// What `gate.ps1` recorded about the run.
#[derive(Clone, Debug, Default)]
pub struct Gate {
    pub label: Option<String>,
    pub seconds: Option<f64>,
    pub build: BTreeMap<String, String>,
    pub settings: BTreeMap<String, String>,
    /// Where the gate ended the measurement: right before it asked for the
    /// close, so the shutdown never counts as gameplay.
    pub measure_end: Option<f64>,
    pub stop_at: Option<f64>,
    pub stop_how: Option<String>,
    pub memory_stop: Option<String>,
    pub killed: Option<String>,
    pub ended_by_itself: Option<String>,
    pub commit_left_min_mb: Option<f64>,
    /// Seconds into the run of that low.
    pub commit_left_min_at_s: Option<f64>,
    pub screenshots: Vec<String>,
    /// The gate's stall stop: the runtime's hang line seen while running.
    pub stall_stop: Option<String>,
    /// The gate's no-device stop: the runtime made no host D3D12 device.
    pub no_device_stop: Option<String>,
    /// The gate's pre-flight adapter check, as it wrote it.
    pub adapter_check: Option<String>,
    /// The adapter the pre-flight found the run would render on.
    pub adapter_pick: Option<String>,
    pub adapter_pick_mb: Option<f64>,
    pub adapter_pick_owns_primary: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub log: String,
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
    pub thresholds: Thresholds,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub play_start: Option<f64>,
    pub play_source: &'static str,
    pub play_end: Option<f64>,
    pub play_s: f64,
    frames: Vec<Frame>,
    /// Indices into `frames` of the windows the statistics use.
    window: Vec<usize>,
    /// The pacing lines in gameplay after the skip (none from builds before
    /// the line).
    pace: Vec<Pace>,
    pace_lines: usize,
    pub gap_play_s: f64,
    pub gap_play_at: Option<f64>,
    pub gap_run_s: f64,
    pub vram_budget_min: Option<f64>,
    pub vram_in_use_max: Option<f64>,
    pub rt_arenas_max: Option<f64>,
    pub commit_left_min: Option<f64>,
    pub warns: BTreeMap<String, u64>,
    pub errors: BTreeMap<String, u64>,
    pub events: Events,
    pub exit_code: Option<u32>,
    pub end_how: Option<String>,
    pub requested_by_gate: bool,
    pub gate: Gate,
    pub mentioned: BTreeMap<String, String>,
    pub input: Vec<String>,
    pub frame_cap: Option<String>,
    pub adapter: AdapterSeen,
    /// The runtime's "no host D3D12 device" warning, its error.
    pub no_device: Option<String>,
    /// The last hang line (time, "no frame begun for N s (still frame M)").
    pub hang_last: Option<(f64, String)>,
    /// When it was not followed by a frame line: the title stalled to the
    /// end of the log (or to the gate's stall stop).
    pub stalled: Option<(f64, String)>,
}

/// What `play.ps1` writes for an exit code (the same table).
pub fn exit_meaning(code: u32) -> &'static str {
    match code {
        0x0000_0000 => "ended normally",
        0xC000_0409 => "a fast fail: an abort (Rust: a failed allocation or a panic while panicking), or the C runtime's",
        0xC000_00FD => "a stack overflow",
        0xC000_0005 => "an access violation",
        0xC000_013A => "Ctrl+C or the console window closed",
        0x887A_0005 => "the host GPU device was lost",
        0x0000_0001 => "ended from outside (Task Manager and the like, or the gate's kill) or an error",
        _ => "see the log's last lines",
    }
}

// The runtime's wording (grep the code for each before changing it).
/// victory-gpu host.rs `fail()`, the shader host's and indirect.rs' checks,
/// victory-hle d3d12x.rs `host_gpu_failed`.
const DEVICE_LOSS: &[&str] = &["host GPU device removed", "device removed:", "DEVICE LOST", "VIctory: host GPU failure"];
/// victory-loader crash.rs (panic hook) and apps/victory run.rs; Rust's own.
const PANIC: &[&str] = &["VIctory: panic on thread", "panicked at", "title main thread panicked"];
/// victory-loader crash.rs `report` (unhandled only: first-chance reports
/// are exceptions the title may handle) and victory-core last_words.rs.
const CRASH: &[&str] = &["VIctory: unhandled exception", "a stack overflow (0x", "STATUS_NO_MEMORY (0x"];
/// victory-core last_words.rs `out_of_memory`, victory-hle xmem.rs.
const OUT_OF_MEMORY: &[&str] = &["the system refused ", "Windows commit limit reached"];
/// victory-loader minidump.rs `watch_for_hangs` (VICTORY_HANG_DUMP).
const HANG_DUMP: &[&str] = &["VIctory: no frame begun for"];
/// victory-gpu host.rs `host()`: no device was made, so nothing is drawn.
const NO_HOST_DEVICE: &[&str] = &["no host D3D12 device"];
/// victory-gpu draw.rs.
const DISPATCH_DROPPED: &[&str] = &["a dispatch without a host pipeline dropped"];
const CARD_FULL: &[&str] = &["the card has no room for more; they wait"];

/// Seconds since 1970 of `2026-12-02T05:22:00.546245Z`.
pub fn parse_time(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || !s.ends_with('Z') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r).and_then(|t| t.parse::<i64>().ok());
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    let frac = match b[19] {
        b'.' => format!("0{}", &s[19..s.len() - 1]).parse::<f64>().ok()?,
        b'Z' => 0.0,
        _ => return None,
    };
    let days = days_from_civil(y, mo, d);
    Some((days * 86_400 + h * 3600 + mi * 60 + se) as f64 + frac)
}

/// `2026-12-02T05:22:00.546Z` of seconds since 1970.
pub fn format_time(t: f64) -> String {
    let ms = (t * 1000.0).round() as i64;
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s, f) = (rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{f:03}Z")
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The line without its terminal colour codes (`ESC [ ... letter`).
fn strip_ansi(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains('\u{1b}') {
        return line.into();
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.clone().next() == Some('[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out.into()
}

/// A log line's parts: time, level, target, message.
struct Parts<'a> {
    t: f64,
    level: &'a str,
    target: &'a str,
    msg: &'a str,
}

fn split(line: &str) -> Option<Parts<'_>> {
    let (stamp, rest) = line.split_once(' ')?;
    let t = parse_time(stamp)?;
    let (level, rest) = rest.trim_start().split_once(' ')?;
    if !matches!(level, "INFO" | "WARN" | "ERROR" | "DEBUG" | "TRACE") {
        return None;
    }
    let (target, msg) = rest.trim_start().split_once(": ")?;
    if target.contains(' ') {
        return None;
    }
    Some(Parts { t, level, target, msg })
}

fn is_number_char(c: char) -> bool {
    c.is_ascii_digit() || c == '.' || c == '-'
}

/// The number right before the first `needle`.
fn number_before(text: &str, needle: &str) -> Option<f64> {
    let head = &text[..text.find(needle)?];
    let start = head.char_indices().rev().find(|&(_, c)| !is_number_char(c)).map_or(0, |(i, c)| i + c.len_utf8());
    head[start..].parse().ok()
}

/// The number right after the first `needle`.
fn number_after(text: &str, needle: &str) -> Option<f64> {
    let tail = &text[text.find(needle)? + needle.len()..];
    let end = tail.find(|c: char| !is_number_char(c)).unwrap_or(tail.len());
    tail[..end].parse().ok()
}

fn frame(t: f64, msg: &str, retain_invalid_fps: bool) -> Option<Frame> {
    let (fps, rest) = msg.split_once(" fps, ")?;
    // Keep an otherwise recognizable frame in its original window so the
    // optional floor sees the same invalid-sample check as a logged NaN.
    let fps = match fps.parse() {
        Ok(value) => value,
        Err(_) if retain_invalid_fps => f64::NAN,
        Err(_) => return None,
    };
    Some(Frame {
        t,
        fps,
        ms: number_before(rest, " ms/frame")?,
        prep: number_after(rest, "ms/frame (")?,
        gpu: number_before(rest, " on the GPU")?,
        draws: number_before(rest, " draws/frame")?,
        dropped: number_before(rest, " without a host pipeline").unwrap_or(0.0),
    })
}

/// `frame pacing: 150 frames in 5001 ms, mean 33.3 ms, median 33.5 ms, p90
/// 34.0 ms, p99 41.5 ms, longest 52.1 ms; over 33.3 ms 40, over 50 ms 1,
/// over 100 ms 0 (present to present)` (victory-gpu pace.rs).
fn pace(t: f64, msg: &str) -> Option<Pace> {
    let rest = msg.strip_prefix("frame pacing: ")?;
    Some(Pace {
        t,
        frames: number_before(rest, " frames in")?,
        p90: number_after(rest, "p90 ")?,
        longest: number_after(rest, "longest ")?,
        over: [number_after(rest, "over 33.3 ms ")?, number_after(rest, "over 50 ms ")?, number_after(rest, "over 100 ms ")?],
    })
}

fn any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

fn min_opt(a: Option<f64>, b: f64) -> Option<f64> {
    Some(a.map_or(b, |a| a.min(b)))
}

fn max_opt(a: Option<f64>, b: f64) -> Option<f64> {
    Some(a.map_or(b, |a| a.max(b)))
}

/// Every `VICTORY_NAME=value` the text mentions (the runtime names its
/// switches with their values in many lines).
fn mentions(text: &str, into: &mut BTreeMap<String, String>) {
    let mut rest = text;
    while let Some(i) = rest.find("VICTORY_") {
        let tail = &rest[i..];
        let name_len = tail.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')).unwrap_or(tail.len());
        let (name, after) = tail.split_at(name_len);
        rest = after;
        if let Some(value) = after.strip_prefix('=') {
            let len = value.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))).unwrap_or(value.len());
            if len > 0 && name.len() > "VICTORY_".len() {
                into.insert(name.to_owned(), value[..len].to_owned());
            }
        }
    }
}

/// Linear-interpolated percentile (`q` in 0..=1) of sorted values.
pub fn percentile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    Some(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
}

fn sorted(values: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut v: Vec<f64> = values.collect();
    v.sort_by(f64::total_cmp);
    v
}

/// Reads a whole log.
pub fn summarise(log_name: &str, text: &str, thresholds: &Thresholds) -> Summary {
    let mut frames = Vec::new();
    let mut paces = Vec::new();
    let (mut start, mut end) = (None::<f64>, None::<f64>);
    let mut play_clock = None;
    let mut s = Summary {
        log: log_name.to_owned(),
        verdict: Verdict::Error,
        reasons: Vec::new(),
        notes: Vec::new(),
        thresholds: thresholds.clone(),
        start: None,
        end: None,
        play_start: None,
        play_source: "none",
        play_end: None,
        play_s: 0.0,
        frames: Vec::new(),
        window: Vec::new(),
        pace: Vec::new(),
        pace_lines: 0,
        gap_play_s: 0.0,
        gap_play_at: None,
        gap_run_s: 0.0,
        vram_budget_min: None,
        vram_in_use_max: None,
        rt_arenas_max: None,
        commit_left_min: None,
        warns: BTreeMap::new(),
        errors: BTreeMap::new(),
        events: Events::default(),
        exit_code: None,
        end_how: None,
        requested_by_gate: false,
        gate: Gate::default(),
        mentioned: BTreeMap::new(),
        input: Vec::new(),
        frame_cap: None,
        adapter: AdapterSeen::default(),
        no_device: None,
        hang_last: None,
        stalled: None,
    };
    // The times the title's end began, by what began it.
    let mut ended_at: Option<f64> = None;
    for raw in text.lines() {
        let line = strip_ansi(raw);
        // (PowerShell may start what it appends with a byte-order mark.)
        let line = line.trim_start_matches('\u{feff}').trim_end();
        let Some(p) = split(line) else {
            // A line of a crash report, stderr, or a launcher's banner.
            count_events(line, &mut s.events);
            continue;
        };
        let own = matches!(p.target, "gate.ps1" | "play.ps1");
        if !own {
            start = Some(start.map_or(p.t, |s: f64| s.min(p.t)));
            end = Some(end.map_or(p.t, |e: f64| e.max(p.t)));
        }
        if p.target == "gate.ps1" {
            gate_line(p.t, p.msg, &mut s);
        } else if p.target == "play.ps1"
            && let Some(hex) = p.msg.strip_prefix("victory.exe exited with 0x")
        {
            s.exit_code = u32::from_str_radix(hex.get(..8).unwrap_or(""), 16).ok();
        }
        // (The gate's copies of stderr and the crash log are searched too.)
        count_events(p.msg, &mut s.events);
        match p.level {
            "WARN" => *s.warns.entry(p.target.to_owned()).or_default() += 1,
            "ERROR" => *s.errors.entry(p.target.to_owned()).or_default() += 1,
            _ => {}
        }
        if own {
            continue;
        }
        mentions(p.msg, &mut s.mentioned);
        if let Some(i) = p.msg.find("no frame begun for ") {
            let what = &p.msg[i..];
            s.hang_last = Some((p.t, what[..what.find(')').map_or(what.len(), |e| e + 1)].to_owned()));
        }
        match p.target {
            "victory_gpu::host" => {
                if let Some(f) = frame(p.t, p.msg, thresholds.min_p5_fps.is_some()) {
                    frames.push(f);
                } else {
                    host_line(p.msg, &mut s);
                }
            }
            "victory_gpu::pace" => {
                if let Some(x) = pace(p.t, p.msg) {
                    paces.push(x);
                }
            }
            "victory_gpu::vram" if p.msg.starts_with("video memory policy") => {
                if let Some(b) = number_after(p.msg, "budget ") {
                    s.vram_budget_min = min_opt(s.vram_budget_min, b);
                }
                if let Some(u) = number_after(p.msg, "in use ") {
                    s.vram_in_use_max = max_opt(s.vram_in_use_max, u);
                }
                if let Some(r) = number_after(p.msg, "ray tracing arenas ") {
                    s.rt_arenas_max = max_opt(s.rt_arenas_max, r);
                }
            }
            "victory_loader::frame_rate" if s.frame_cap.is_none() => {
                if let Some(i) = p.msg.find(" rate=") {
                    s.frame_cap = Some(format!("the title's frame rate setting read as {}", &p.msg[i + 6..]));
                }
            }
            "victory_hle::modules::lifecycle" => {
                if let Some((why, _)) = p.msg.split_once(": suspending the title") {
                    ended_at.get_or_insert(p.t);
                    s.end_how.get_or_insert_with(|| why.to_owned());
                } else if p.msg.starts_with("title suspended") || p.msg.starts_with("title did not finish suspending") {
                    ended_at.get_or_insert(p.t);
                    s.end_how.get_or_insert_with(|| p.msg.split(';').next().unwrap_or("").to_owned());
                }
            }
            "victory_core::last_words" if p.msg.contains("(console event ") => {
                ended_at.get_or_insert(p.t);
                s.end_how.get_or_insert_with(|| p.msg.split(" (console event").next().unwrap_or("").to_owned());
            }
            _ => {}
        }
        if p.target.starts_with("victory_hle::modules::gameinput") && p.msg.starts_with("input: ") {
            if p.msg.starts_with("input: the play clock starts") {
                play_clock.get_or_insert(p.t);
            }
            if s.input.len() < 16 {
                s.input.push(format!("{} {}", format_time(p.t), p.msg));
            }
        }
        if let Some(left) = number_before(p.msg, " MB left to commit").or_else(|| number_after(p.msg, "commit left ")) {
            s.commit_left_min = min_opt(s.commit_left_min, left);
        }
        // last_words: "the PC's commit {used} MB of {limit} MB".
        if let (Some(used), Some(limit)) = (number_after(p.msg, "the PC's commit "), number_after(p.msg, " MB of ")) {
            s.commit_left_min = min_opt(s.commit_left_min, limit - used);
        }
    }
    if let Some(left) = s.gate.commit_left_min_mb {
        s.commit_left_min = min_opt(s.commit_left_min, left);
    }
    s.start = start;
    s.end = end;
    frames.sort_by(|a, b| a.t.total_cmp(&b.t));
    s.pace_lines = paces.len();
    judge(&mut s, frames, play_clock, ended_at);
    // The pacing lines in gameplay after the skip: each covers the 5 s
    // before it, so one counts once it ends past the start and the skip.
    if let (Some(a), Some(b)) = (s.play_start, s.play_end) {
        let from = a + s.thresholds.skip_s;
        s.pace = paces.into_iter().filter(|x| x.t >= from + 4.5 && x.t <= b).collect();
    }
    s
}

fn count_events(text: &str, e: &mut Events) {
    if !text.contains(' ') {
        return;
    }
    e.device_loss += u64::from(any(text, DEVICE_LOSS));
    e.panic += u64::from(any(text, PANIC));
    e.crash += u64::from(any(text, CRASH));
    e.out_of_memory += u64::from(any(text, OUT_OF_MEMORY));
    e.hang_dump += u64::from(any(text, HANG_DUMP));
    e.no_host_device += u64::from(any(text, NO_HOST_DEVICE));
    e.dispatch_dropped += u64::from(any(text, DISPATCH_DROPPED));
    e.textures_wait_card_full += u64::from(any(text, CARD_FULL));
}

/// The text between the `"` that ends `needle` and the next `"`.
fn quoted_after<'a>(text: &'a str, needle: &str) -> Option<&'a str> {
    let rest = &text[text.find(needle)? + needle.len()..];
    Some(&rest[..rest.find('"')?])
}

/// A `victory_gpu::host` line other than the frame line: the adapter, where
/// the frames are shown, no device (victory-gpu host.rs).
fn host_line(msg: &str, s: &mut Summary) {
    let a = &mut s.adapter;
    if msg.starts_with("host D3D12 adapter ") {
        a.name = quoted_after(msg, "adapter=\"").map(str::to_owned);
        a.vram_mb = number_after(msg, "vram_mb=");
    } else if msg.starts_with("presenting across adapters") {
        // The desktop's primary output, or the title window's monitor
        // (which names no primary output), another adapter's.
        a.across = Some(true);
        if let Some(owner) = quoted_after(msg, "belongs to \"") {
            a.primary_output_adapter = Some(owner.to_owned());
        }
    } else if msg.starts_with("presenting on the adapter that owns the desktop's primary output") {
        a.across = Some(false);
        a.primary_output_adapter = quoted_after(msg, "): \"").map(str::to_owned);
    } else if let Some(rest) = msg.strip_prefix("no host D3D12 device") {
        let why = rest.split_once("error=").map_or(rest.trim_start_matches([';', ' ']), |(_, e)| e);
        s.no_device.get_or_insert_with(|| why.trim().to_owned());
    }
}

/// One `gate.ps1: ...` line (scripts/gate.ps1 writes them; docs/gate.md).
fn gate_line(t: f64, msg: &str, s: &mut Summary) {
    let g = &mut s.gate;
    if let Some(rest) = msg.strip_prefix("setting ") {
        if let Some((k, v)) = rest.split_once('=') {
            g.settings.insert(k.trim().to_owned(), v.to_owned());
        }
    } else if let Some(rest) = msg.strip_prefix("build ") {
        if let Some((k, v)) = rest.split_once('=') {
            g.build.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    } else if let Some(rest) = msg.strip_prefix("run ") {
        for part in rest.split_whitespace() {
            match part.split_once('=') {
                Some(("label", v)) => g.label = Some(v.to_owned()),
                Some(("seconds", v)) => g.seconds = v.parse().ok(),
                _ => {}
            }
        }
    } else if msg.starts_with("measurement ends") {
        g.measure_end.get_or_insert(t);
    } else if let Some(how) = msg.strip_prefix("stop requested") {
        g.stop_at.get_or_insert(t);
        g.stop_how.get_or_insert_with(|| how.trim_start_matches([' ', ':']).to_owned());
    } else if let Some(what) = msg.strip_prefix("memory stop") {
        g.memory_stop = Some(what.trim_start_matches([' ', ':']).to_owned());
    } else if let Some(what) = msg.strip_prefix("stall stop") {
        g.stall_stop = Some(what.trim_start_matches([' ', ':']).to_owned());
    } else if let Some(what) = msg.strip_prefix("no-device stop") {
        g.no_device_stop = Some(what.trim_start_matches([' ', ':']).to_owned());
    } else if let Some(what) = msg.strip_prefix("adapter check: ") {
        g.adapter_check = Some(what.to_owned());
        g.adapter_pick = quoted_after(what, "picked \"").map(str::to_owned);
        g.adapter_pick_mb = number_before(what, " MB dedicated");
        g.adapter_pick_owns_primary = match what.split_once("owns the desktop's primary output: ") {
            Some((_, rest)) if rest.starts_with("yes") => Some(true),
            Some((_, rest)) if rest.starts_with("no") => Some(false),
            _ => None,
        };
    } else if let Some(what) = msg.strip_prefix("killed") {
        g.killed = Some(what.trim_start_matches([' ', ':']).to_owned());
    } else if let Some(what) = msg.strip_prefix("ended by itself") {
        g.ended_by_itself = Some(what.trim_start_matches([' ', ':']).to_owned());
    } else if let Some(n) = number_after(msg, "commit left lowest ") {
        g.commit_left_min_mb = Some(n);
        g.commit_left_min_at_s = number_after(msg, " MB at ");
    } else if msg.starts_with("screenshot") && g.screenshots.len() < 64 {
        g.screenshots.push(msg.to_owned());
    }
}

/// Gameplay, the statistics' windows, gaps and the verdict.
fn judge(s: &mut Summary, frames: Vec<Frame>, play_clock: Option<f64>, ended_at: Option<f64>) {
    let th = s.thresholds.clone();
    // Gameplay starts at the play clock, else at the start of the first
    // window of a sustained run of high draw counts.
    let sustained = frames
        .windows(SUSTAINED_WINDOWS)
        .position(|w| w.iter().all(|f| f.net_draws() >= SUSTAINED_DRAWS));
    (s.play_start, s.play_source) = match (play_clock, sustained) {
        (Some(t), _) => (Some(t), "play clock"),
        (None, Some(i)) => (Some(if i > 0 { frames[i - 1].t } else { frames[i].t - 5.0 }), "draw count"),
        (None, None) => (None, "none"),
    };
    // Gameplay ends where the gate ended the measurement (right before its
    // close) or asked for the end, else where the title's end began, else at
    // the last line.
    let stop = s.gate.stop_at;
    let play_end = [s.gate.measure_end, stop, ended_at, s.end].into_iter().flatten().reduce(f64::min);
    s.play_end = play_end;
    s.play_s = match (s.play_start, play_end) {
        (Some(a), Some(b)) => (b - a).max(0.0),
        _ => 0.0,
    };
    // A window counts once it lies wholly after the start and the skip.
    if let (Some(a), Some(b)) = (s.play_start, play_end) {
        let from = a + th.skip_s;
        s.window = (1..frames.len()).filter(|&i| frames[i - 1].t >= from - 0.5 && frames[i].t <= b).collect();
    }
    // Gaps between frame lines (and from the last one to the end).
    let gaps = |lo: f64, hi: f64| -> (f64, Option<f64>) {
        let times: Vec<f64> = frames.iter().map(|f| f.t).filter(|&t| t >= lo && t <= hi).collect();
        let mut best = (0.0, None);
        let mut prev = lo;
        for &t in times.iter().chain(std::iter::once(&hi)) {
            if t - prev > best.0 {
                best = (t - prev, Some(prev));
            }
            prev = t;
        }
        best
    };
    if let (Some(first), Some(b)) = (frames.first(), play_end) {
        s.gap_run_s = gaps(first.t, b).0;
    }
    if let (Some(a), Some(b)) = (s.play_start, play_end) {
        (s.gap_play_s, s.gap_play_at) = gaps(a, b);
    }
    // Did the gate ask for the end, and before anything else ended it?
    s.requested_by_gate = match stop {
        Some(t) => s.gate.ended_by_itself.is_none() && ended_at.is_none_or(|e| e >= t - 0.5),
        None => false,
    };
    // A hang line with no frame line after it: the title stalled and never
    // came back (to the end of the log, or to the gate's stall stop).
    let last_frame = frames.last().map(|f| f.t);
    s.stalled = s.hang_last.clone().filter(|(t, _)| last_frame.is_none_or(|f| f < *t));
    s.frames = frames;

    let e = &s.events;
    let crashed_by_code = matches!(s.exit_code, Some(0xC000_0005 | 0xC000_0409 | 0xC000_00FD));
    let lost_by_code = s.exit_code == Some(0x887A_0005);
    let ended = ended_at.is_some() || s.exit_code.is_some() || stop.is_some() || e.crash + e.panic + e.device_loss > 0;
    let stall = stall_reason(s, ended);
    let no_device = s.no_device.clone().or_else(|| s.gate.no_device_stop.clone());
    if let Some(why) = no_device {
        let hint = if why.contains("matched no hardware adapter") { " (victory adapters lists the adapters and what a pin picks)" } else { "" };
        let stop = if s.gate.no_device_stop.is_some() { "; the gate's no-device stop ended the run" } else { "" };
        s.reasons.push(format!("no host D3D12 device: {why}{hint}; the layer rendered nothing, so the run cannot be judged{stop}"));
        s.verdict = Verdict::Error;
    } else if s.frames.is_empty()
        && let Some(stall) = stall.clone()
    {
        // Never one frame line, but the title stopped making frames: a
        // stall of the run, not a log that cannot be read.
        s.reasons.push(stall);
        s.verdict = Verdict::Fail;
    } else if s.frames.is_empty() {
        s.reasons.push("no frame lines (victory_gpu::host: ... fps): the log cannot be judged".into());
        s.verdict = Verdict::Error;
    } else if s.play_start.is_none() && !ended && stall.is_none() {
        s.reasons.push("the log ends before gameplay, with no end recorded (truncated?)".into());
        s.verdict = Verdict::Error;
    } else {
        if let Some(target) = th.min_p5_fps {
            if s.window.is_empty() || s.window.iter().any(|&i| !s.frames[i].fps.is_finite() || s.frames[i].fps < 0.0) {
                s.reasons.push(format!("cannot judge the {target} fps target: missing or invalid gameplay FPS samples"));
            } else if let Some(p5) = s.stats(|f| f.fps).p5
                && p5 < target
            {
                s.reasons.push(format!("gameplay window p5 is {p5} fps (at least {target} fps required)"));
            }
        }
        let r = &mut s.reasons;
        match s.play_start {
            None => r.push(format!(
                "gameplay never started (no play clock line, no {SUSTAINED_WINDOWS} frame lines in a row at {SUSTAINED_DRAWS} draws or more less those dropped); at least {} s needed",
                th.min_play_s
            )),
            Some(_) if s.play_s < th.min_play_s => {
                r.push(format!("only {:.0} s in gameplay (at least {} s, --min-play-s)", s.play_s, th.min_play_s))
            }
            _ => {}
        }
        if e.device_loss > 0 || lost_by_code {
            r.push(format!("the host GPU device was lost ({} lines{})", e.device_loss, if lost_by_code { ", exit 0x887A0005" } else { "" }));
        }
        if e.panic > 0 {
            r.push(format!("a panic ({} lines)", e.panic));
        }
        if e.crash > 0 || crashed_by_code {
            let code = s.exit_code.filter(|_| crashed_by_code).map(|c| format!(", exit {c:#010X}")).unwrap_or_default();
            r.push(format!("a crash ({} lines{code})", e.crash));
        }
        if s.gap_play_s > th.max_gap_s {
            r.push(format!(
                "{:.1} s without a frame line in gameplay from {} (at most {} s, --max-gap-s)",
                s.gap_play_s,
                s.gap_play_at.map_or("?".into(), format_time),
                th.max_gap_s
            ));
        }
        if let Some(stall) = stall {
            r.push(stall);
        }
        if th.fail_on_memory_stop
            && let Some(m) = &s.gate.memory_stop
        {
            r.push(format!("the gate's memory stop ended the run: {m}"));
        }
        // (A stall already says how the run ended.)
        if th.require_gate_stop && !s.requested_by_gate && s.stalled.is_none() {
            let g = &s.gate;
            let gate_run = g.label.is_some() || !g.build.is_empty() || !g.settings.is_empty();
            r.push(match (stop, &g.ended_by_itself, &s.end_how) {
                (_, Some(what), _) => format!("victory.exe ended by itself before the gate's stop ({what})"),
                (None, None, how) if gate_run => format!(
                    "the run ended without a stop from the gate ({}; the gate recorded the run but no stop)",
                    how.as_deref().unwrap_or("how it ended is not recorded")
                ),
                (None, None, Some(how)) => format!("the run ended without a stop from the gate ({how}; no gate.ps1 lines at all: not a gate run?)"),
                (None, None, None) => "the run ended without a stop from the gate (no gate.ps1 lines at all: not a gate run?)".into(),
                (Some(_), None, how) => format!("the title's end began before the gate's stop ({})", how.as_deref().unwrap_or("?")),
            });
        }
        s.verdict = if s.reasons.is_empty() { Verdict::Pass } else { Verdict::Fail };
    }
    // Worth knowing, not failing.
    let n = &mut s.notes;
    if let Some(k) = &s.gate.killed {
        n.push(format!("the gate killed victory.exe: {k}"));
    }
    if s.events.hang_dump > 0 {
        n.push(format!("{} hang dump lines (VICTORY_HANG_DUMP)", s.events.hang_dump));
    }
    if s.events.out_of_memory > 0 {
        n.push(format!("{} refused-allocation lines (commit limit)", s.events.out_of_memory));
    }
    if s.exit_code.is_none() {
        n.push("no exit code recorded (play.ps1 writes it with -Log once victory.exe has ended; the launcher does not; a run cut short, by a kill or the PC stopping, has none)".into());
    }
    if s.gate.settings.is_empty() {
        n.push("no settings recorded (gate.ps1 appends them after the run: not a gate run, or the gate never got to the end of it): gate-compare cannot prove this run comparable".into());
    }
    if s.adapter.across == Some(true) {
        n.push(format!(
            "presenting across adapters: the desktop's primary output belongs to \"{}\", the title rendered on \"{}\"",
            s.adapter.primary_output_adapter.as_deref().unwrap_or("?"),
            s.adapter.name.as_deref().unwrap_or("?")
        ));
    }
    if s.play_source == "draw count" {
        n.push(format!(
            "gameplay detected by draw count ({SUSTAINED_WINDOWS} frame lines in a row at {SUSTAINED_DRAWS}+ draws run a frame less those dropped without a host pipeline): loading screens or an engine cutscene may count"
        ));
    }
    if !s.frames.is_empty() && s.pace_lines == 0 {
        n.push("no frame pacing lines (a build before victory_gpu::pace): no per-frame statistics, only the frame lines' one-second samples".into());
    }
    if s.window.is_empty() && !s.frames.is_empty() {
        n.push("no frame line in gameplay after the skip: no frame statistics".into());
    }
}

/// Why a stalled run fails: the hang line, when, and how the log ends.
fn stall_reason(s: &Summary, ended: bool) -> Option<String> {
    let g = &s.gate;
    let Some((t, what)) = &s.stalled else {
        return g.stall_stop.as_ref().map(|m| format!("the gate's stall stop ended the run: {m}"));
    };
    let mut r = format!("the title stalled: \"{what}\" at {}, and no frame line after it", format_time(*t));
    if let Some(m) = &g.stall_stop {
        r += &format!("; the gate's stall stop ended the run ({m})");
    } else if !ended && let Some(end) = s.end {
        r += &format!(
            "; the log ends {:.0} s later with no end recorded (no exit code, no gate.ps1 lines: the run, or the PC, stopped there)",
            end - t
        );
    }
    Some(r)
}

/// The pacing lines over gameplay.
struct Pacing {
    lines: usize,
    frames: f64,
    p90_worst: Option<f64>,
    p90_median: Option<f64>,
    longest: Option<f64>,
    /// Frames over each of [`LONG_FRAME_MS`].
    frames_over: [f64; 3],
    /// Lines (5 s intervals) whose longest frame was over each.
    lines_over: [usize; 3],
}

/// Statistics of a quantity over the windows.
struct Stats {
    median: Option<f64>,
    p5: Option<f64>,
    p95: Option<f64>,
    max: Option<f64>,
}

impl Summary {
    fn stats(&self, f: impl Fn(&Frame) -> f64) -> Stats {
        let v = sorted(self.window.iter().map(|&i| f(&self.frames[i])));
        Stats {
            median: percentile(&v, 0.5),
            p5: percentile(&v, 0.05),
            p95: percentile(&v, 0.95),
            max: v.last().copied(),
        }
    }

    fn share_under(&self, fps: f64) -> Option<f64> {
        (!self.window.is_empty())
            .then(|| self.window.iter().filter(|&&i| self.frames[i].fps < fps).count() as f64 / self.window.len() as f64)
    }

    fn pacing(&self) -> Pacing {
        let p90 = sorted(self.pace.iter().map(|x| x.p90));
        let mut frames_over = [0.0; 3];
        let mut lines_over = [0; 3];
        for x in &self.pace {
            for ((frames, lines), (over, ms)) in frames_over.iter_mut().zip(&mut lines_over).zip(x.over.iter().zip(LONG_FRAME_MS)) {
                *frames += over;
                *lines += usize::from(x.longest > ms);
            }
        }
        Pacing {
            lines: self.pace.len(),
            frames: self.pace.iter().map(|x| x.frames).sum(),
            p90_worst: p90.last().copied(),
            p90_median: percentile(&p90, 0.5),
            longest: self.pace.iter().map(|x| x.longest).reduce(f64::max),
            frames_over,
            lines_over,
        }
    }

    /// The frame cap the gate gave the run (`VICTORY_FRAME_INTERVAL_MS`),
    /// else the one the log mentions.
    pub fn frame_cap_setting(&self) -> Option<String> {
        let (v, whose) = match self.gate.settings.get(FRAME_CAP_SETTING) {
            Some(v) => (v, "recorded by the gate"),
            None => (self.mentioned.get(FRAME_CAP_SETTING)?, "mentioned in the log"),
        };
        Some(match v.trim().parse::<f64>() {
            Ok(ms) if ms <= 0.0 => format!("uncapped ({FRAME_CAP_SETTING}={v}, {whose})"),
            Ok(ms) => format!("{:.1} fps ({FRAME_CAP_SETTING}={v}, {whose})", 1000.0 / ms),
            Err(_) => format!("{FRAME_CAP_SETTING}={v} ({whose})"),
        })
    }

    #[cfg(test)]
    fn fps_median(&self) -> Option<f64> {
        self.stats(|f| f.fps).median
    }

    pub fn to_json(&self) -> Json {
        let th = &self.thresholds;
        let fps = self.stats(|f| f.fps);
        let ms = self.stats(|f| f.ms);
        let prep = self.stats(|f| f.prep);
        let gpu = self.stats(|f| f.gpu);
        let e = &self.events;
        let map = |m: &BTreeMap<String, u64>| Json::Obj(m.iter().map(|(k, v)| (k.clone(), Json::from(*v))).collect());
        let smap = |m: &BTreeMap<String, String>| Json::Obj(m.iter().map(|(k, v)| (k.clone(), Json::from(v.as_str()))).collect());
        let g = &self.gate;
        Json::obj()
            .with("schema", SCHEMA)
            .with("log", self.log.as_str())
            .with("verdict", self.verdict.name())
            .with("reasons", self.reasons.iter().map(|r| Json::from(r.as_str())).collect::<Vec<_>>())
            .with("notes", self.notes.iter().map(|r| Json::from(r.as_str())).collect::<Vec<_>>())
            .with(
                "thresholds",
                Json::obj()
                    .with("min_play_s", th.min_play_s)
                    .with("min_p5_fps", th.min_p5_fps)
                    .with("skip_s", th.skip_s)
                    .with("max_gap_s", th.max_gap_s)
                    .with("require_gate_stop", th.require_gate_stop)
                    .with("fail_on_memory_stop", th.fail_on_memory_stop)
                    .with("under_30_fps", UNDER_30_FPS)
                    .with("under_25_fps", UNDER_25_FPS),
            )
            .with("start", self.start.map(format_time))
            .with("end", self.end.map(format_time))
            .with("duration_s", self.start.zip(self.end).map(|(a, b)| b - a))
            .with(
                "gameplay",
                Json::obj()
                    .with("source", self.play_source)
                    .with("start", self.play_start.map(format_time))
                    .with("end", self.play_end.map(format_time))
                    .with("seconds", self.play_s)
                    .with("windows", self.window.len())
                    .with("measurement_end_by_gate", g.measure_end.map(format_time)),
            )
            .with(
                "fps",
                Json::obj()
                    .with("median", fps.median)
                    .with("p5", fps.p5)
                    .with("p95", fps.p95)
                    .with("share_under_30", self.share_under(UNDER_30_FPS))
                    .with("share_under_25", self.share_under(UNDER_25_FPS)),
            )
            .with("frame_ms", Json::obj().with("median", ms.median).with("p95", ms.p95).with("max", ms.max))
            .with("preparing_ms", Json::obj().with("median", prep.median).with("max", prep.max))
            .with("gpu_ms", Json::obj().with("median", gpu.median).with("max", gpu.max))
            .with("pacing", {
                let pc = self.pacing();
                Json::obj()
                    .with("lines_in_log", self.pace_lines)
                    .with("lines_in_gameplay", pc.lines)
                    .with("frames", pc.frames)
                    .with("p90_ms_worst", pc.p90_worst)
                    .with("p90_ms_median", pc.p90_median)
                    .with("longest_ms", pc.longest)
                    .with("frames_over_33_3_ms", pc.frames_over[0])
                    .with("frames_over_50_ms", pc.frames_over[1])
                    .with("frames_over_100_ms", pc.frames_over[2])
                    .with("lines_longest_over_33_3_ms", pc.lines_over[0])
                    .with("lines_longest_over_50_ms", pc.lines_over[1])
                    .with("lines_longest_over_100_ms", pc.lines_over[2])
            })
            .with(
                "frame_gap",
                Json::obj()
                    .with("longest_in_gameplay_s", self.gap_play_s)
                    .with("at", self.gap_play_at.map(format_time))
                    .with("longest_in_run_s", self.gap_run_s),
            )
            .with(
                "memory",
                Json::obj()
                    .with("vram_budget_min_mb", self.vram_budget_min)
                    .with("vram_in_use_max_mb", self.vram_in_use_max)
                    .with("rt_arenas_max_mb", self.rt_arenas_max)
                    .with("commit_left_min_mb", self.commit_left_min)
                    .with("gate_commit_left_min_mb", g.commit_left_min_mb)
                    .with("gate_commit_left_min_at_run_s", g.commit_left_min_at_s),
            )
            .with("warns_by_module", map(&self.warns))
            .with("errors_by_module", map(&self.errors))
            .with(
                "events",
                Json::obj()
                    .with("device_loss", e.device_loss)
                    .with("panic", e.panic)
                    .with("crash", e.crash)
                    .with("out_of_memory", e.out_of_memory)
                    .with("hang_dump", e.hang_dump)
                    .with("dispatch_dropped_without_pipeline", e.dispatch_dropped)
                    .with("textures_wait_card_full", e.textures_wait_card_full)
                    .with("no_host_device", e.no_host_device),
            )
            .with(
                "stall",
                self.stalled.as_ref().map(|(t, what)| {
                    Json::obj().with("at", format_time(*t)).with("line", what.as_str()).with("gate_stall_stop", g.stall_stop.as_deref())
                }),
            )
            .with("no_host_device", self.no_device.as_deref().or(g.no_device_stop.as_deref()))
            .with(
                "adapter",
                Json::obj()
                    .with("name", self.adapter.name.as_deref())
                    .with("vram_mb", self.adapter.vram_mb)
                    .with("primary_output_adapter", self.adapter.primary_output_adapter.as_deref())
                    .with("presenting_across_adapters", self.adapter.across)
                    .with("gate_pick", g.adapter_pick.as_deref())
                    .with("gate_pick_dedicated_mb", g.adapter_pick_mb)
                    .with("gate_pick_owns_primary_output", g.adapter_pick_owns_primary)
                    .with("gate_check", g.adapter_check.as_deref()),
            )
            .with(
                "exit",
                Json::obj()
                    .with("code", self.exit_code.map(|c| format!("{c:#010X}").replace("0X", "0x")))
                    .with("meaning", self.exit_code.map(exit_meaning))
                    .with("end_began_with", self.end_how.as_deref())
                    .with("requested_by_gate", self.requested_by_gate)
                    .with("stop", g.stop_how.as_deref())
                    .with("memory_stop", g.memory_stop.as_deref())
                    .with("stall_stop", g.stall_stop.as_deref())
                    .with("no_device_stop", g.no_device_stop.as_deref())
                    .with("killed", g.killed.as_deref())
                    .with("ended_by_itself", g.ended_by_itself.as_deref()),
            )
            .with(
                "identity",
                Json::obj()
                    .with("label", g.label.as_deref())
                    .with("nominal_seconds", g.seconds)
                    .with("build", if g.build.is_empty() { Json::Null } else { smap(&g.build) })
                    .with("frame_cap", self.frame_cap.as_deref())
                    .with("frame_cap_setting", self.frame_cap_setting().as_deref()),
            )
            .with("settings", if g.settings.is_empty() { Json::Null } else { smap(&g.settings) })
            .with("settings_mentioned_in_log", smap(&self.mentioned))
            .with("input", self.input.iter().map(|l| Json::from(l.as_str())).collect::<Vec<_>>())
            .with("screenshots", g.screenshots.iter().map(|l| Json::from(l.as_str())).collect::<Vec<_>>())
    }

    /// The summary for people.
    pub fn text(&self) -> String {
        use std::fmt::Write as _;
        let mut o = String::new();
        let f1 = |v: Option<f64>| v.map_or("-".into(), |v| format!("{v:.1}"));
        let f0 = |v: Option<f64>| v.map_or("-".into(), |v| format!("{v:.0}"));
        let pct = |v: Option<f64>| v.map_or("-".into(), |v| format!("{:.0}%", v * 100.0));
        let _ = writeln!(o, "{}  {}", self.verdict.name(), self.log);
        for r in &self.reasons {
            let _ = writeln!(o, "  reason: {r}");
        }
        for n in &self.notes {
            let _ = writeln!(o, "  note:   {n}");
        }
        let dur = self.start.zip(self.end).map(|(a, b)| b - a);
        let _ = writeln!(o, "duration     {} s ({} to {})", f0(dur), self.start.map_or("-".into(), format_time), self.end.map_or("-".into(), format_time));
        let _ = writeln!(
            o,
            "gameplay     {:.0} s from {} (by {}), {} windows after a skip of {} s",
            self.play_s,
            self.play_start.map_or("-".into(), format_time),
            self.play_source,
            self.window.len(),
            self.thresholds.skip_s
        );
        let fps = self.stats(|f| f.fps);
        let _ = writeln!(
            o,
            "fps          median {}  p5 {}  p95 {}  windows under 30 {}  under 25 {}",
            f1(fps.median),
            f1(fps.p5),
            f1(fps.p95),
            pct(self.share_under(UNDER_30_FPS)),
            pct(self.share_under(UNDER_25_FPS))
        );
        if let Some(target) = self.thresholds.min_p5_fps {
            let _ = writeln!(o, "fps target   gameplay window p5 at least {target} fps");
        }
        let (ms, prep, gpu) = (self.stats(|f| f.ms), self.stats(|f| f.prep), self.stats(|f| f.gpu));
        let _ = writeln!(o, "frame ms     median {}  p95 {}  max {}", f1(ms.median), f1(ms.p95), f1(ms.max));
        let _ = writeln!(o, "preparing ms median {}  max {}   GPU ms median {}  max {}", f1(prep.median), f1(prep.max), f1(gpu.median), f1(gpu.max));
        let pc = self.pacing();
        if pc.lines > 0 {
            let _ = writeln!(
                o,
                "pacing       every frame, {} lines of 5 s in gameplay ({:.0} frames): p90 worst {} ms, median {} ms; longest frame {} ms; \
                 frames over 33.3/50/100 ms {:.0}/{:.0}/{:.0}; lines whose longest was over 33.3/50/100 ms {}/{}/{}",
                pc.lines,
                pc.frames,
                f1(pc.p90_worst),
                f1(pc.p90_median),
                f1(pc.longest),
                pc.frames_over[0],
                pc.frames_over[1],
                pc.frames_over[2],
                pc.lines_over[0],
                pc.lines_over[1],
                pc.lines_over[2]
            );
        } else {
            let _ = writeln!(o, "pacing       - ({} frame pacing lines in the log, none in gameplay)", self.pace_lines);
        }
        let _ = writeln!(
            o,
            "frame gap    longest {:.1} s in gameplay (from {}), {:.1} s in the run",
            self.gap_play_s,
            self.gap_play_at.map_or("-".into(), format_time),
            self.gap_run_s
        );
        let _ = writeln!(
            o,
            "memory       VRAM budget min {} MB, in use max {} MB, ray tracing arenas max {} MB; lowest left to commit {} MB{}",
            f0(self.vram_budget_min),
            f0(self.vram_in_use_max),
            f0(self.rt_arenas_max),
            f0(self.commit_left_min),
            match (self.gate.commit_left_min_mb, self.gate.commit_left_min_at_s) {
                (Some(mb), Some(at)) => format!(" (the gate's sampling: {mb:.0} MB at {at:.1} s into the run)"),
                _ => String::new(),
            }
        );
        let e = &self.events;
        let _ = writeln!(
            o,
            "events       device loss {}, panic {}, crash {}, out of memory {}, hang dump {}, dispatch dropped without pipeline {}, textures waiting (card full) {}, no host device {}",
            e.device_loss, e.panic, e.crash, e.out_of_memory, e.hang_dump, e.dispatch_dropped, e.textures_wait_card_full, e.no_host_device
        );
        let a = &self.adapter;
        let _ = writeln!(
            o,
            "adapter      {}{}{}",
            a.name.as_deref().map_or("not in the log".to_owned(), |n| format!("\"{n}\"")),
            a.vram_mb.map_or(String::new(), |mb| format!(" ({mb:.0} MB)")),
            match (a.across, &a.primary_output_adapter) {
                (Some(true), Some(owner)) => format!("; presenting across adapters: the primary output is \"{owner}\"'s"),
                (Some(false), _) => "; it owns the desktop's primary output".to_owned(),
                _ => String::new(),
            }
        );
        if let Some(check) = &self.gate.adapter_check {
            let _ = writeln!(o, "             the gate's check: {check}");
        }
        let list = |m: &BTreeMap<String, u64>| {
            let mut v: Vec<_> = m.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            v.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ")
        };
        let _ = writeln!(o, "WARN         {}", if self.warns.is_empty() { "none".into() } else { list(&self.warns) });
        if !self.errors.is_empty() {
            let _ = writeln!(o, "ERROR        {}", list(&self.errors));
        }
        let code = self.exit_code.map_or("not recorded".into(), |c| format!("{c:#010X} ({})", exit_meaning(c)).replacen("0X", "0x", 1));
        let _ = writeln!(
            o,
            "exit         {code}; the end began with: {}; requested by the gate: {}",
            self.end_how.as_deref().unwrap_or("-"),
            if self.requested_by_gate { "yes" } else { "no" }
        );
        let g = &self.gate;
        if let Some(k) = &g.killed {
            let _ = writeln!(o, "             killed: {k}");
        }
        let build = if g.build.is_empty() {
            "not recorded (no gate.ps1 lines: not a gate run, or the gate never got to the end of it)".to_owned()
        } else {
            g.build.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
        };
        let _ = writeln!(o, "build        {build}");
        let _ = writeln!(o, "frame cap    {}", self.frame_cap_setting().unwrap_or_else(|| "not recorded".into()));
        if let Some(cap) = &self.frame_cap {
            let _ = writeln!(o, "             {cap}");
        }
        let _ = writeln!(
            o,
            "settings     {} recorded by the gate; {} VICTORY_ names with a value mentioned in the log",
            g.settings.len(),
            self.mentioned.len()
        );
        for l in &self.input {
            let _ = writeln!(o, "input        {l}");
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic time: seconds after 2030-01-01T00:00:00Z.
    fn ts(t: f64) -> String {
        format_time(1_893_456_000.0 + t)
    }

    fn line(t: f64, level: &str, target: &str, msg: &str) -> String {
        format!("{}  {level} {target}: {msg}\n", ts(t))
    }

    /// The runtime's frame line, our own numbers.
    fn frame_line(t: f64, fps: f64, draws: u32) -> String {
        frame_line_dropping(t, fps, draws, 0)
    }

    fn frame_line_dropping(t: f64, fps: f64, draws: u32, dropped: u32) -> String {
        line(
            t,
            "INFO",
            "victory_gpu::host",
            &format!(
                "{fps:.1} fps, {:.1} ms/frame (12.5 preparing: copies 1.0 ms 2.0 MB, textures 0.1 ms 0.2 MB; 9.5 on the GPU; 1.0 copying back 1.0 MB), {draws} draws/frame, dropped {dropped} without a host pipeline (7 being made) and 0 indirect; heap buffers 0.0 passes 0.0 ms",
                1000.0 / fps
            ),
        )
    }

    /// victory-gpu pace.rs' line, our own numbers.
    fn pace_line(t: f64, p90: f64, longest: f64, over: [u32; 3]) -> String {
        line(
            t,
            "INFO",
            "victory_gpu::pace",
            &format!(
                "frame pacing: 150 frames in 5001 ms, mean 33.3 ms, median 33.5 ms, p90 {p90:.1} ms, p99 41.5 ms, longest {longest:.1} ms; over 33.3 ms {}, over 50 ms {}, over 100 ms {} (present to present)",
                over[0], over[1], over[2]
            ),
        )
    }

    /// A gate run: boot, `play_from` s of menus, then gameplay at `fps`
    /// until the gate's stop at `stop`; ends cleanly.
    fn gate_run(play_from: f64, stop: f64, fps: f64) -> String {
        let mut log = String::new();
        let mut t = 2.0;
        while t < stop {
            let draws = if t < play_from { 12 } else { 3000 };
            log += &frame_line(t, if t < play_from { 60.0 } else { fps }, draws);
            if t as u64 % 10 == 2 {
                log += &line(
                    t + 0.1,
                    "INFO",
                    "victory_gpu::vram",
                    "video memory policy (VICTORY_VRAM_POLICY): budget 14000 MB, aiming under 12000 MB (85%), in use 9000 MB (64% of the budget); buffers' copies 10 MB, ray tracing arenas 2000 MB, swap chain 64 MB",
                );
            }
            t += 5.0;
        }
        log += &line(stop + 0.7, "INFO", "victory_hle::modules::lifecycle", "window closed: suspending the title constrained=1 routines=2");
        log += &line(stop + 0.8, "INFO", "victory_hle::modules::lifecycle", "title suspended; ending the title");
        log += &line(stop + 1.0, "INFO", "play.ps1", "victory.exe exited with 0x00000000 (ended normally); it was C:\\x\\victory.exe");
        log += &line(0.0, "INFO", "gate.ps1", "run label=test seconds=420");
        log += &line(0.0, "INFO", "gate.ps1", "build victory_sha256=abc123");
        log += &line(0.0, "INFO", "gate.ps1", "setting VICTORY_BVH_BUILDER=1");
        log += &line(0.0, "INFO", "gate.ps1", "setting VICTORY_LOG_FILE=C:\\out\\victory.log");
        log += &line(stop, "INFO", "gate.ps1", "stop requested (WM_SYSCOMMAND SC_CLOSE to the main window) at 420 s");
        log += &line(stop + 2.0, "INFO", "gate.ps1", "commit left lowest 3500 MB");
        log
    }

    #[test]
    fn times_go_both_ways() {
        let t = parse_time("2026-12-02T05:22:00.546245Z").unwrap();
        assert_eq!(format_time(t), "2026-12-02T05:22:00.546Z");
        assert_eq!(parse_time("2030-01-01T00:00:00Z"), Some(1_893_456_000.0));
        assert_eq!(parse_time("2024-02-29T12:00:00.5Z").map(format_time).as_deref(), Some("2024-02-29T12:00:00.500Z"));
        assert!(parse_time("2026-12-02 05:22:00Z").is_none());
    }

    #[test]
    fn colour_codes_go() {
        let coloured = "\u{1b}[2m2030-01-01T00:00:01.000000Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \u{1b}[2mvictory_gpu::host\u{1b}[0m\u{1b}[2m:\u{1b}[0m hi";
        let plain = strip_ansi(coloured);
        let p = split(&plain).unwrap();
        assert_eq!((p.level, p.target, p.msg), ("INFO", "victory_gpu::host", "hi"));
    }

    #[test]
    fn a_frame_line_reads() {
        let l = frame_line(1.0, 29.7, 4321);
        let p = split(l.trim_end()).unwrap();
        let f = frame(p.t, p.msg, false).unwrap();
        assert_eq!((f.fps, f.ms, f.prep, f.gpu, f.draws), (29.7, 33.7, 12.5, 9.5, 4321.0));
    }

    #[test]
    fn optional_fps_target_uses_only_measured_gameplay() {
        let mut log = gate_run(60.0, 420.0, 40.0);
        // Six slow gameplay windows lower p5 while leaving the median at 40.
        for t in (62..92).step_by(5) {
            log = log.replace(&frame_line(t as f64, 40.0, 3000), &frame_line(t as f64, 25.0, 3000));
        }
        let judge = |target, skip_s| {
            let thresholds = Thresholds { min_p5_fps: Some(target), skip_s, ..Thresholds::default() };
            summarise("x.log", &log, &thresholds)
        };
        assert_eq!(judge(25.0, 0.0).verdict, Verdict::Pass);
        assert_eq!(judge(30.0, 0.0).verdict, Verdict::Fail);
        assert_eq!(judge(40.0, 40.0).verdict, Verdict::Pass);
        let empty = judge(1.0, 420.0);
        assert_eq!(empty.verdict.exit_code(), 2);
        assert!(empty.reasons.iter().any(|r| r.contains("missing or invalid gameplay FPS samples")));
        assert_eq!(judge(40.0, 40.0).to_json().at(&["thresholds", "min_p5_fps"]).and_then(Json::num), Some(40.0));
    }

    #[test]
    fn invalid_fps_fails_the_floor_only_in_the_measured_window() {
        let clean = gate_run(60.0, 420.0, 40.0);
        let sample = frame_line(102.0, 40.0, 3000);
        for bad in ["oops", "NaN", "inf", "-1"] {
            let log = clean.replace(&sample, &sample.replace("40.0 fps", &format!("{bad} fps")));
            let baseline = summarise("x.log", &log, &Thresholds::default());
            assert_eq!(baseline.verdict.exit_code(), 0);
            assert_eq!(baseline.to_json().at(&["thresholds", "min_p5_fps"]), Some(&Json::Null));
            let mut th = Thresholds { min_p5_fps: Some(40.0), ..Thresholds::default() };
            let failed = summarise("x.log", &log, &th);
            assert_eq!(failed.verdict.exit_code(), 2);
            assert!(failed.reasons.iter().any(|r| r.contains("missing or invalid gameplay FPS samples")));
            th.skip_s = 60.0;
            assert_eq!(summarise("x.log", &log, &th).verdict.exit_code(), 0);
        }
    }

    #[test]
    fn a_clean_gate_run_passes() {
        let s = summarise("x.log", &gate_run(60.0, 420.0, 29.8), &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Pass, "{}", s.text());
        assert_eq!(s.play_source, "draw count");
        // Gameplay from the window before the first high-draw line.
        assert!((s.play_s - (420.0 - 57.0)).abs() < 0.01, "{}", s.play_s);
        assert_eq!(s.fps_median(), Some(29.8));
        assert_eq!(s.share_under(UNDER_30_FPS), Some(0.0));
        assert_eq!(s.exit_code, Some(0));
        assert!(s.requested_by_gate);
        assert_eq!(s.vram_budget_min, Some(14000.0));
        assert_eq!(s.rt_arenas_max, Some(2000.0));
        assert_eq!(s.commit_left_min, Some(3500.0));
        assert_eq!(s.gate.settings["VICTORY_BVH_BUILDER"], "1");
        assert_eq!(s.mentioned.get("VICTORY_VRAM_POLICY"), None, "a name without a value is no setting");
        let json = Json::parse(&s.to_json().pretty()).unwrap();
        assert_eq!(json.at(&["verdict"]).and_then(Json::str), Some("PASS"));
        assert_eq!(json.at(&["exit", "code"]).and_then(Json::str), Some("0x00000000"));
        assert_eq!(json.at(&["settings", "VICTORY_BVH_BUILDER"]).and_then(Json::str), Some("1"));
    }

    #[test]
    fn the_play_clock_wins_and_the_skip_skips() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(100.0, "INFO", "victory_hle::modules::gameinput::script", "input: the play clock starts (the title has drawn its world for a while, or it was marked) menu_s=80.0");
        // Slow at first, then steady.
        log += &frame_line(103.0, 10.0, 3000);
        let th = Thresholds { skip_s: 10.0, min_play_s: 200.0, ..Thresholds::default() };
        let s = summarise("x.log", &log, &th);
        assert_eq!(s.play_source, "play clock");
        assert!((s.play_s - 320.0).abs() < 0.01);
        assert_eq!(s.verdict, Verdict::Pass, "{}", s.text());
        assert!(s.window.iter().all(|&i| s.frames[i].t >= 1_893_456_000.0 + 110.0));
        assert_eq!(s.fps_median(), Some(29.8));
        assert_eq!(s.input.len(), 1);
    }

    #[test]
    fn short_lost_gapped_and_unasked_runs_fail() {
        // Too short.
        let s = summarise("x.log", &gate_run(60.0, 200.0, 29.8), &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail);
        assert!(s.reasons[0].contains("in gameplay"), "{:?}", s.reasons);
        // Device lost: the runtime's error, and the exit code.
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(300.0, "ERROR", "victory_gpu::host", "host GPU device removed after a submission of 3 lists; device removed: 0x887A0006");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail);
        assert!(s.reasons.iter().any(|r| r.contains("device was lost")));
        assert_eq!(s.errors["victory_gpu::host"], 1);
        // A panic in the gate's copy of stderr, and a bare one.
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(421.0, "INFO", "gate.ps1", "stderr: thread 'x' panicked at src\\a.rs:1:2:");
        log += "VIctory: panic on thread \"y\": boom\n";
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.events.panic, 2);
        assert_eq!(s.verdict, Verdict::Fail);
        // A hang: frames stop for 30 s.
        let log: String = gate_run(60.0, 420.0, 29.8)
            .lines()
            .filter(|l| !(l.contains(" fps, ") && (200..230).any(|t| l.contains(&ts(t as f64 + 2.0)[..19]))))
            .map(|l| format!("{l}\n"))
            .collect();
        let s = summarise("x.log", &log, &Thresholds::default());
        assert!(s.gap_play_s > 30.0, "{}", s.gap_play_s);
        assert!(s.reasons.iter().any(|r| r.contains("without a frame line")), "{:?}", s.reasons);
        // Ended by itself first.
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(380.0, "INFO", "gate.ps1", "ended by itself at 380 s");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert!(s.gate.stop_at.is_some() && !s.requested_by_gate);
        assert!(s.reasons.iter().any(|r| r.contains("ended by itself")), "{:?}", s.reasons);
        // Not a gate run at all: fails unless told otherwise.
        let log: String = gate_run(60.0, 420.0, 29.8).lines().filter(|l| !l.contains("gate.ps1")).map(|l| format!("{l}\n")).collect();
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail);
        assert!(s.reasons.iter().any(|r| r.contains("not a gate run")), "{:?}", s.reasons);
        let s = summarise("x.log", &log, &Thresholds { require_gate_stop: false, ..Thresholds::default() });
        assert_eq!(s.verdict, Verdict::Pass, "{:?}", s.reasons);
        assert_eq!(s.end_how.as_deref(), Some("window closed"));
    }

    #[test]
    fn memory_stop_and_kill_are_recorded() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(419.0, "INFO", "gate.ps1", "memory stop: commit left under 1638 MB for 20 s (lowest 900 MB)");
        log += &line(480.0, "INFO", "gate.ps1", "killed after 60 s without exiting");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail);
        assert!(s.reasons.iter().any(|r| r.contains("memory stop")));
        assert!(s.notes.iter().any(|n| n.contains("killed")));
        let s = summarise("x.log", &log, &Thresholds { fail_on_memory_stop: false, ..Thresholds::default() });
        assert_eq!(s.verdict, Verdict::Pass, "{:?}", s.reasons);
    }

    #[test]
    fn unjudgeable_logs_are_errors() {
        let s = summarise("x.log", &line(1.0, "INFO", "victory_loader::tls", "static TLS redirected"), &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Error);
        // Frames, menus only, and the log just stops.
        let log: String = (0..20).map(|i| frame_line(f64::from(i) * 5.0, 60.0, 10)).collect();
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Error, "{:?}", s.reasons);
        // Menus only but cleanly stopped by the gate: a FAIL (never played).
        let s = summarise("x.log", &gate_run(1000.0, 420.0, 60.0), &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail);
        assert!(s.reasons[0].contains("never started"));
    }

    #[test]
    fn warns_and_bad_events_are_counted() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(100.0, "WARN", "victory_gpu::draw", "a dispatch without a host pipeline dropped pipeline=0x1");
        log += &line(101.0, "WARN", "victory_gpu::draw", "textures picked by index: the card has no room for more; they wait");
        log += &line(102.0, "WARN", "victory_gpu::commit", "commit valve (VICTORY_COMMIT_VALVE=0: off): 2100 MB left to commit, under the floor");
        log += &line(103.0, "WARN", "victory_loader::minidump", "VIctory: no frame begun for 20 s (still frame 9): every thread's stack in x");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.warns["victory_gpu::draw"], 2);
        assert_eq!((s.events.dispatch_dropped, s.events.textures_wait_card_full, s.events.hang_dump), (1, 1, 1));
        assert_eq!(s.commit_left_min, Some(2100.0));
        assert_eq!(s.mentioned["VICTORY_COMMIT_VALVE"], "0");
        assert!(s.text().contains("victory_gpu::draw 2"));
    }

    #[test]
    fn dropped_work_is_not_gameplay() {
        // Menus to 60 s, then a minute of frames that run 1,920 draws and
        // drop 1,919 (pipelines being made), then the world from 120 s.
        let with = |dropped: u32| -> String {
            let mut log: String = gate_run(120.0, 480.0, 29.8)
                .lines()
                .filter(|l| !(l.contains(" fps, ") && split(l).is_some_and(|p| (60.0..120.0).contains(&(p.t - 1_893_456_000.0)))))
                .map(|l| format!("{l}\n"))
                .collect();
            for i in 0..12 {
                log += &frame_line_dropping(62.0 + 5.0 * f64::from(i), 25.0, 1920, dropped);
            }
            log
        };
        let s = summarise("x.log", &with(1919), &Thresholds::default());
        assert_eq!(s.play_source, "draw count");
        assert!((s.play_start.unwrap() - (1_893_456_000.0 + 117.0)).abs() < 0.01, "{}", s.text());
        assert!(s.notes.iter().any(|n| n.contains("less those dropped")), "{:?}", s.notes);
        // Read back from the line.
        let p = split(frame_line_dropping(1.0, 30.0, 1920, 1919).trim_end()).map(|p| frame(p.t, p.msg, false).unwrap()).unwrap();
        assert_eq!((p.draws, p.dropped, p.net_draws()), (1920.0, 1919.0, 1.0));
        // The same draws with little dropped are gameplay.
        let s = summarise("x.log", &with(100), &Thresholds::default());
        assert!((s.play_start.unwrap() - (1_893_456_000.0 + 57.0)).abs() < 0.01, "{}", s.text());
    }

    #[test]
    fn pacing_lines_count_in_gameplay_only() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        // Before gameplay: ignored however bad.
        log += &pace_line(30.0, 90.0, 900.0, [100, 100, 100]);
        log += &pace_line(100.0, 34.0, 41.0, [20, 0, 0]);
        log += &pace_line(105.0, 36.5, 120.0, [30, 2, 1]);
        log += &pace_line(110.0, 33.6, 52.0, [5, 1, 0]);
        // After the measurement's end: the shutdown, ignored.
        log += &pace_line(424.0, 33.6, 3000.0, [1, 1, 1]);
        let s = summarise("x.log", &log, &Thresholds::default());
        let pc = s.pacing();
        assert_eq!(pc.lines, 3, "{}", s.text());
        assert_eq!((pc.p90_worst, pc.p90_median, pc.longest), (Some(36.5), Some(34.0), Some(120.0)));
        assert_eq!(pc.frames_over, [55.0, 3.0, 1.0]);
        assert_eq!(pc.lines_over, [3, 2, 1]);
        assert!(s.text().contains("p90 worst 36.5 ms"), "{}", s.text());
        let json = Json::parse(&s.to_json().pretty()).unwrap();
        assert_eq!(json.at(&["pacing", "lines_longest_over_50_ms"]).and_then(Json::num), Some(2.0));
        // A log without them says so.
        let s = summarise("x.log", &gate_run(60.0, 420.0, 29.8), &Thresholds::default());
        assert!(s.notes.iter().any(|n| n.contains("no frame pacing lines")), "{:?}", s.notes);
    }

    #[test]
    fn the_measurement_ends_before_the_close() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        // The gate ended the measurement at 400 s (its close was slow to be noted).
        log += &line(400.0, "INFO", "gate.ps1", "measurement ends at 400 s: memory stop (hard)");
        log += &line(403.0, "INFO", "gate.ps1", "commit left lowest 412 MB at 399.5 s into the run (the system's, sampled every 0.5 s)");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert!((s.play_end.unwrap() - (1_893_456_000.0 + 400.0)).abs() < 0.01);
        assert!(s.frames.iter().enumerate().filter(|(i, _)| s.window.contains(i)).all(|(_, f)| f.t <= 1_893_456_000.0 + 400.0));
        assert_eq!((s.gate.commit_left_min_mb, s.gate.commit_left_min_at_s), (Some(412.0), Some(399.5)));
        assert_eq!(s.commit_left_min, Some(412.0));
        assert!(s.text().contains("412 MB at 399.5 s"), "{}", s.text());
    }

    #[test]
    fn the_frame_cap_is_read_from_the_settings() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        assert_eq!(summarise("x.log", &log, &Thresholds::default()).frame_cap_setting(), None);
        log += &line(0.0, "INFO", "gate.ps1", "setting VICTORY_FRAME_INTERVAL_MS=33.333");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.frame_cap_setting().as_deref(), Some("30.0 fps (VICTORY_FRAME_INTERVAL_MS=33.333, recorded by the gate)"));
        log += &line(0.0, "INFO", "gate.ps1", "setting VICTORY_FRAME_INTERVAL_MS=0");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert!(s.frame_cap_setting().unwrap().starts_with("uncapped"));
    }

    /// The start of a run: the runtime's boot lines up to its host device.
    fn boot(log: &mut String) {
        *log += &line(0.5, "INFO", "victory_loader::tls", "static TLS redirected");
        *log += &line(0.6, "INFO", "victory_hle::modules::gameinput::script", "input: the menu clock starts (the title presented) presents=1");
    }

    #[test]
    fn no_host_device_says_so() {
        // 2026-12-02 10:02: VICTORY_D3D12_ADAPTER=9070 matched nothing; 420 s of nothing, stopped by the gate.
        let mut log = String::new();
        boot(&mut log);
        log += &line(
            0.7,
            "WARN",
            "victory_gpu::host",
            "no host D3D12 device; command lists will not run error=VICTORY_D3D12_ADAPTER=9070 matched no hardware adapter (0x887A0002)",
        );
        log += &line(420.0, "INFO", "victory_hle::modules::lifecycle", "window closed: suspending the title constrained=1 routines=2");
        log += &line(421.0, "INFO", "play.ps1", "victory.exe exited with 0x00000000 (ended normally); it was C:\\x\\victory.exe");
        log += &line(0.0, "INFO", "gate.ps1", "run label=ab2-base seconds=420");
        log += &line(420.0, "INFO", "gate.ps1", "stop requested (WM_SYSCOMMAND SC_CLOSE to the main window) at 420 s: 420 s");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Error);
        assert_eq!(s.reasons.len(), 1, "{:?}", s.reasons);
        assert!(s.reasons[0].starts_with("no host D3D12 device: VICTORY_D3D12_ADAPTER=9070 matched no hardware adapter (0x887A0002)"), "{:?}", s.reasons);
        assert!(s.reasons[0].contains("victory adapters"), "{:?}", s.reasons);
        assert!(!s.reasons[0].contains("no frame lines"));
        assert_eq!(s.events.no_host_device, 1);
        let json = Json::parse(&s.to_json().pretty()).unwrap();
        assert_eq!(
            json.at(&["no_host_device"]).and_then(Json::str),
            Some("VICTORY_D3D12_ADAPTER=9070 matched no hardware adapter (0x887A0002)")
        );
        // The gate's stop for it, with the runtime's line too.
        log += &line(1.0, "INFO", "gate.ps1", "no-device stop: the layer made no host D3D12 device at 1 s");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Error);
        assert!(s.reasons[0].ends_with("the gate's no-device stop ended the run"), "{:?}", s.reasons);
    }

    /// 2026-12-02 10:14: rendering on the RX 9070 XT, presenting on the
    /// integrated adapter's output; frame 6, then the hang line at 20 s, a
    /// few more lines, and the PC froze: no exit, no gate lines.
    fn stalled_run() -> String {
        let mut log = String::new();
        boot(&mut log);
        log += &line(0.8, "INFO", "victory_gpu::host", "host D3D12 adapter adapter=\"AMD Radeon RX 9070 XT\" vendor=0x1002 device=0x7550 vram_mb=16191");
        log += &line(
            0.8,
            "WARN",
            "victory_gpu::host",
            "presenting across adapters: the desktop's primary output (\\\\.\\DISPLAY1) belongs to \"AMD Radeon(TM) Graphics\", the title renders on \"AMD Radeon RX 9070 XT\"; connect the display to the rendering adapter, or pin the adapter that owns it (VICTORY_D3D12_ADAPTER)",
        );
        log += &line(0.9, "INFO", "victory_gpu::host", "host D3D12 device ready");
        log += &line(
            21.5,
            "WARN",
            "victory_loader::minidump",
            "VIctory: no frame begun for 20 s (still frame 6): every thread's stack in C:\\d\\victory-1-2-hang.dmp",
        );
        log += &line(34.2, "INFO", "victory_hle::modules::net", "HTTP connection blocked destination=x:443");
        log
    }

    #[test]
    fn a_stalled_run_fails_and_says_where() {
        let s = summarise("x.log", &stalled_run(), &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail, "{}", s.text());
        assert_eq!(s.reasons.len(), 1, "{:?}", s.reasons);
        let r = &s.reasons[0];
        assert!(r.starts_with("the title stalled: \"no frame begun for 20 s (still frame 6)\" at 2030-01-01T00:00:21.500Z"), "{r}");
        assert!(r.contains("the log ends 13 s later with no end recorded"), "{r}");
        assert_eq!(s.adapter.name.as_deref(), Some("AMD Radeon RX 9070 XT"));
        assert_eq!(s.adapter.vram_mb, Some(16191.0));
        assert_eq!((s.adapter.across, s.adapter.primary_output_adapter.as_deref()), (Some(true), Some("AMD Radeon(TM) Graphics")));
        assert!(s.notes.iter().any(|n| n.starts_with("presenting across adapters")), "{:?}", s.notes);
        let json = Json::parse(&s.to_json().pretty()).unwrap();
        assert_eq!(json.at(&["adapter", "name"]).and_then(Json::str), Some("AMD Radeon RX 9070 XT"));
        assert_eq!(json.at(&["adapter", "presenting_across_adapters"]), Some(&Json::Bool(true)));
        assert_eq!(json.at(&["stall", "line"]).and_then(Json::str), Some("no frame begun for 20 s (still frame 6)"));
        assert!(s.text().contains("adapter      \"AMD Radeon RX 9070 XT\" (16191 MB); presenting across adapters"), "{}", s.text());
        // Stopped by the gate's stall stop instead.
        let mut log = stalled_run();
        log += &line(22.0, "INFO", "gate.ps1", "run label=x seconds=420");
        log += &line(22.0, "INFO", "gate.ps1", "stall stop: the title stalled at 22 s: VIctory: no frame begun for 20 s (still frame 6)");
        log += &line(22.0, "INFO", "gate.ps1", "measurement ends at 22 s: stall stop");
        log += &line(22.0, "INFO", "gate.ps1", "stop requested (WM_SYSCOMMAND SC_CLOSE to the main window) at 22 s: stall stop");
        log += &line(22.1, "INFO", "gate.ps1", "killed: victory 1 had not ended 0 s after the close");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Fail);
        assert!(s.reasons[0].contains("the gate's stall stop ended the run (the title stalled at 22 s"), "{:?}", s.reasons);
        assert_eq!(Json::parse(&s.to_json().pretty()).unwrap().at(&["exit", "stall_stop"]).and_then(Json::str).map(|t| t.starts_with("the title stalled")), Some(true));
        // A hang the title came back from is a note and a gap, not a stall.
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(103.0, "WARN", "victory_loader::minidump", "VIctory: no frame begun for 20 s (still frame 900): every thread's stack in x");
        let s = summarise("x.log", &log, &Thresholds::default());
        assert!(s.stalled.is_none() && !s.reasons.iter().any(|r| r.contains("stalled")), "{:?}", s.reasons);
    }

    #[test]
    fn the_adapter_and_the_gates_check_are_recorded() {
        let mut log = gate_run(60.0, 420.0, 29.8);
        log += &line(0.8, "INFO", "victory_gpu::host", "host D3D12 adapter adapter=\"AMD Radeon RX 9070 XT\" vendor=0x1002 device=0x7550 vram_mb=16191");
        log += &line(0.8, "INFO", "victory_gpu::host", "presenting on the adapter that owns the desktop's primary output (\\\\.\\DISPLAY2): \"AMD Radeon RX 9070 XT\"");
        log += &line(
            0.0,
            "INFO",
            "gate.ps1",
            "adapter check: picked \"AMD Radeon RX 9070 XT\" (adapter 1), 16304 MB dedicated, owns the desktop's primary output: yes; pinned by name (VICTORY_D3D12_ADAPTER=RX 9070)",
        );
        let s = summarise("x.log", &log, &Thresholds::default());
        assert_eq!(s.verdict, Verdict::Pass, "{:?}", s.reasons);
        assert_eq!((s.adapter.across, s.adapter.primary_output_adapter.as_deref()), (Some(false), Some("AMD Radeon RX 9070 XT")));
        assert_eq!(s.gate.adapter_pick.as_deref(), Some("AMD Radeon RX 9070 XT"));
        assert_eq!((s.gate.adapter_pick_mb, s.gate.adapter_pick_owns_primary), (Some(16304.0), Some(true)));
        let json = Json::parse(&s.to_json().pretty()).unwrap();
        assert_eq!(json.at(&["adapter", "gate_pick_dedicated_mb"]).and_then(Json::num), Some(16304.0));
        assert_eq!(json.at(&["adapter", "gate_pick_owns_primary_output"]), Some(&Json::Bool(true)));
        assert!(s.text().contains("it owns the desktop's primary output"), "{}", s.text());
    }

    #[test]
    fn a_gate_run_is_not_called_no_gate_run() {
        // victory.exe ended by itself: the gate wrote that, and no stop.
        let log: String = gate_run(60.0, 420.0, 29.8).lines().filter(|l| !l.contains("stop requested")).map(|l| format!("{l}\n")).collect();
        let mut ended = log.clone();
        ended += &line(421.0, "INFO", "gate.ps1", "ended by itself at 421 s, before the gate's stop");
        let s = summarise("x.log", &ended, &Thresholds::default());
        assert!(s.reasons.iter().any(|r| r.starts_with("victory.exe ended by itself before the gate's stop")), "{:?}", s.reasons);
        assert!(!s.reasons.iter().any(|r| r.contains("not a gate run")), "{:?}", s.reasons);
        // The gate's lines without a stop line.
        let s = summarise("x.log", &log, &Thresholds::default());
        assert!(s.reasons.iter().any(|r| r.contains("the gate recorded the run but no stop")), "{:?}", s.reasons);
        assert!(!s.reasons.iter().any(|r| r.contains("not a gate run")), "{:?}", s.reasons);
    }

    #[test]
    fn percentiles_interpolate() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile(&v, 0.5), Some(3.0));
        assert_eq!(percentile(&v, 0.05), Some(1.2));
        assert_eq!(percentile(&[], 0.5), None);
        assert_eq!(exit_meaning(0x887A_0005), "the host GPU device was lost");
    }
}
