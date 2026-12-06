//! Routes from a file (`VICTORY_BENCH_ROUTE=file:<path>`) and the position
//! recorder's lines (`VICTORY_BENCH_ROUTE_RECORD=<file>`): the text format,
//! the thinning of the points, the path along them. Pure: no game calls.
//!
//! A route file is lines of `key value` (the header, anywhere in the file)
//! and points, `#` starting a comment:
//!
//! ```text
//! name     keylento-vc          # the name the log lines use (default: the file's stem)
//! mode     drive                # flight | drive | boat
//! vehicle  current              # current | blista | none | 0x<16 hex digits, a model key>
//! time     12:00                # the clock, held (hour or hour:minute)
//! weather  sunny                # held; VICTORY_BENCH_ROUTE_WEATHER, when set, wins
//! loop     no                   # yes: around again from the last point to the first
//! end      stay                 # a one-way route at its end: stay | restart
//! speed    30                   # m/s: the flight's speed, the AI's cruise speed
//! height   40                   # flight: metres over the points (over the ground where a point has no z)
//! thin     60                   # metres: a point closer than this to the last one kept is left out
//! reach    30                   # drive/boat: a point counts as reached within this many metres
//! sweep    yes                  # flight: the camera sweeps +-60 degrees around the heading
//! -2556 6948                    # a point: x y
//! -2405 6862.5 12.5             # or x y z
//! 4.0 -2399.1 7170.2 14.2 182 vehicle 12.3 0x2c2aed8cdc208c27 0.6   # or a recorder line as it is
//! ```

use super::{heading, joaat};

/// How the route is gone along.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The noclip flight along the points (the vehicle, or the player on
    /// foot, moved by the route each frame, collision off).
    Flight,
    /// The game's AI drives the vehicle from point to point (with traffic).
    Drive,
    /// As `drive`, with a boat on water (the same AI task: whether it steers
    /// a boat is untested).
    Boat,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Flight => "flight",
            Mode::Drive => "drive",
            Mode::Boat => "boat",
        }
    }
}

/// The vehicle the route uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vehicle {
    /// The one the player sits in when the route starts.
    Current,
    /// None: the player on foot (flight only).
    None,
    /// One made at the first point, by its 64-bit model key (the Dinka
    /// Blista's is the only one known by name).
    Key(u64),
}

/// The Dinka Blista's model key (the fork found it by playing).
pub const BLISTA: u64 = 0x2C2A_ED8C_DC20_8C27;

/// What a one-way route does at its last point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtEnd {
    /// It stays there (the line "finished" said once).
    Stay,
    /// It starts again from the first point.
    Restart,
}

/// A point of a route; `z` where the file gives one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
    pub z: Option<f32>,
}

impl Point {
    pub fn xy(self) -> (f32, f32) {
        (self.x, self.y)
    }

    /// The distance to `o` (over z too where both have one).
    pub fn distance(self, o: Point) -> f32 {
        let dz = match (self.z, o.z) {
            (Some(a), Some(b)) => a - b,
            _ => 0.0,
        };
        ((self.x - o.x).powi(2) + (self.y - o.y).powi(2) + dz * dz).sqrt()
    }
}

/// A route read from a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub name: String,
    pub mode: Mode,
    pub vehicle: Vehicle,
    pub hour: i32,
    pub minute: i32,
    /// The weather's name, lower case (none: the default).
    pub weather: Option<String>,
    pub looped: bool,
    pub at_end: AtEnd,
    pub speed: f32,
    pub height: f32,
    pub thin: f32,
    pub reach: f32,
    pub sweep: bool,
    /// The points after thinning.
    pub points: Vec<Point>,
    /// How many points the file had.
    pub read: usize,
}

impl Plan {
    /// The route's length in metres (with the way back to the first point
    /// when it loops).
    pub fn length(&self) -> f32 {
        Path::new(&self.points, self.looped).total
    }

    /// The weather name and its hash: the file's, or `default` (also when the
    /// file names none).
    pub fn weather_or(&self, default: &(String, u32)) -> (String, u32) {
        match &self.weather {
            Some(w) => (w.clone(), joaat(w.as_bytes())),
            None => default.clone(),
        }
    }
}

/// The defaults per mode: speed (m/s), thin and reach (metres).
pub fn defaults(mode: Mode) -> (f32, f32, f32) {
    match mode {
        Mode::Flight => (30.0, 10.0, 30.0),
        Mode::Drive => (30.0, 60.0, 30.0),
        Mode::Boat => (20.0, 60.0, 30.0),
    }
}

/// The flight's default height over the points.
pub const HEIGHT: f32 = 40.0;

/// What a recorder line says the player was in.
pub const ON_FOOT: &str = "foot";
pub const IN_VEHICLE: &str = "vehicle";

fn yes_no(v: &str) -> Result<bool, String> {
    match v {
        "yes" | "on" | "1" | "true" => Ok(true),
        "no" | "off" | "0" | "false" => Ok(false),
        _ => Err(format!("{v:?} is not yes or no")),
    }
}

fn number(v: &str, lo: f32, hi: f32) -> Result<f32, String> {
    v.parse::<f32>()
        .ok()
        .filter(|n| n.is_finite() && (lo..=hi).contains(n))
        .ok_or_else(|| format!("{v:?} is not a number from {lo} to {hi}"))
}

/// `12`, `23:30`: hour and minute.
fn time(v: &str) -> Result<(i32, i32), String> {
    let bad = || format!("{v:?} is not a time (hour, or hour:minute)");
    let (h, m) = v.split_once(':').unwrap_or((v, "0"));
    let h: i32 = h.parse().map_err(|_| bad())?;
    let m: i32 = m.parse().map_err(|_| bad())?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return Err(bad());
    }
    Ok((h, m))
}

fn vehicle(v: &str) -> Result<Vehicle, String> {
    match v {
        "current" => Ok(Vehicle::Current),
        "none" | "foot" => Ok(Vehicle::None),
        "blista" => Ok(Vehicle::Key(BLISTA)),
        _ => match v.strip_prefix("0x") {
            Some(hex) if !hex.is_empty() && hex.len() <= 16 => {
                u64::from_str_radix(hex, 16).map(Vehicle::Key).map_err(|_| format!("{v:?} is not a model key"))
            }
            _ => Err(format!(
                "vehicle {v:?}: only current, none, blista or a model key 0x... are known (the game's 64-bit model key of a \
                 name cannot be made here; sit in the vehicle and use current)"
            )),
        },
    }
}

/// A weather name: letters, digits, `_`, 1 to 32 of them.
pub fn weather_name(v: &str) -> Option<String> {
    let v = v.trim().to_ascii_lowercase();
    (!v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).then_some(v)
}

/// A point line: `x y`, `x y z`, or a recorder line (`seconds x y z heading
/// foot|vehicle speed model below`, at least the first seven).
fn point(fields: &[&str]) -> Result<Point, String> {
    let n = |v: &str| v.parse::<f32>().ok().filter(|n| n.is_finite()).ok_or_else(|| format!("{v:?} is not a number"));
    let p = match fields.len() {
        2 => Point { x: n(fields[0])?, y: n(fields[1])?, z: None },
        3 => Point { x: n(fields[0])?, y: n(fields[1])?, z: Some(n(fields[2])?) },
        k if k >= 7 && (fields[5] == ON_FOOT || fields[5] == IN_VEHICLE) => {
            n(fields[0])?;
            Point { x: n(fields[1])?, y: n(fields[2])?, z: Some(n(fields[3])?) }
        }
        k => return Err(format!("a point is x y, x y z or a recorder line; this has {k} fields")),
    };
    if p.x.abs() > 20_000.0 || p.y.abs() > 20_000.0 || p.z.is_some_and(|z| !(-500.0..=3000.0).contains(&z)) {
        return Err("a point off the map (x and y within 20000, z from -500 to 3000)".into());
    }
    Ok(p)
}

/// Reads a route file; `stem` names it when it names itself not.
pub fn parse(text: &str, stem: &str) -> Result<Plan, String> {
    let mut name = None;
    let mut mode = None;
    let mut vehicle_ = None;
    let mut clock = (12, 0);
    let mut weather = None;
    let mut looped = None;
    let mut at_end = AtEnd::Stay;
    let (mut speed, mut height, mut thin, mut reach, mut sweep) = (None, HEIGHT, None, None, None);
    let mut points = Vec::new();
    for (k, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let at = |e: String| format!("line {}: {e}", k + 1);
        let fields: Vec<&str> = line.split_whitespace().collect();
        let first = fields[0];
        if first.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.') {
            points.push(point(&fields).map_err(at)?);
            continue;
        }
        let key = first.to_ascii_lowercase();
        let value = fields[1..].join(" ").to_ascii_lowercase();
        if value.is_empty() {
            return Err(at(format!("{key} needs a value")));
        }
        let v = value.as_str();
        match key.as_str() {
            "name" => {
                let ok = v.len() <= 40 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
                name = Some(ok.then(|| v.to_owned()).ok_or_else(|| at(format!("name {v:?}: letters, digits, - _ . only, 40 at most")))?);
            }
            "mode" => {
                mode = Some(match v {
                    "flight" | "fly" => Mode::Flight,
                    "drive" => Mode::Drive,
                    "boat" => Mode::Boat,
                    "walk" => {
                        return Err(at(
                            "mode walk: no walking task native could be checked in this build; use mode flight with vehicle none \
                             and a small height and speed (the player glides along the points)"
                                .into(),
                        ));
                    }
                    _ => return Err(at(format!("mode {v:?}: flight, drive or boat"))),
                })
            }
            "vehicle" | "model" => vehicle_ = Some(vehicle(v).map_err(at)?),
            "time" | "hour" => clock = time(v).map_err(at)?,
            "weather" => weather = Some(weather_name(v).ok_or_else(|| at(format!("weather {v:?}: letters, digits and _ only")))?),
            "loop" => looped = Some(yes_no(v).map_err(at)?),
            "end" => {
                at_end = match v {
                    "stay" => AtEnd::Stay,
                    "restart" => AtEnd::Restart,
                    _ => return Err(at(format!("end {v:?}: stay or restart"))),
                }
            }
            "speed" => speed = Some(number(v, 1.0, 120.0).map_err(at)?),
            "height" => height = number(v, -50.0, 500.0).map_err(at)?,
            "thin" => thin = Some(number(v, 0.0, 5000.0).map_err(at)?),
            "reach" => reach = Some(number(v, 2.0, 500.0).map_err(at)?),
            "sweep" => sweep = Some(yes_no(v).map_err(at)?),
            _ => return Err(at(format!("unknown key {key:?}"))),
        }
    }
    let mode = mode.ok_or("no mode line (flight, drive or boat)")?;
    let vehicle_ = vehicle_.unwrap_or(if mode == Mode::Flight { Vehicle::Key(BLISTA) } else { Vehicle::Current });
    if vehicle_ == Vehicle::None && mode != Mode::Flight {
        return Err(format!("mode {} needs a vehicle (current, blista or a model key), not none", mode.name()));
    }
    let (default_speed, default_thin, default_reach) = defaults(mode);
    let thin_m = thin.unwrap_or(default_thin);
    let looped = looped.unwrap_or(true);
    let read = points.len();
    let points = thin_points(&points, thin_m, looped);
    if points.len() < 2 {
        return Err(format!("{} points after thinning ({read} read, {thin_m} m apart at least): a route needs two", points.len()));
    }
    Ok(Plan {
        name: name.unwrap_or_else(|| default_name(stem)),
        mode,
        vehicle: vehicle_,
        hour: clock.0,
        minute: clock.1,
        weather,
        looped,
        at_end,
        speed: speed.unwrap_or(default_speed),
        height,
        thin: thin_m,
        reach: reach.unwrap_or(default_reach),
        sweep: sweep.unwrap_or(mode == Mode::Flight),
        points,
        read,
    })
}

/// A route name from a file stem: its letters, digits, `-`, `_`, `.`.
pub fn default_name(stem: &str) -> String {
    let s: String = stem.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).take(40).collect();
    if s.is_empty() { "file".into() } else { s.to_ascii_lowercase() }
}

/// The points with every one closer than `min` metres to the last one kept
/// left out; the first and the last always kept (the last instead of a
/// kept one too close to it), and for a loop the last left out when it is
/// within `min` of the first (the way back closes the loop).
pub fn thin_points(points: &[Point], min: f32, looped: bool) -> Vec<Point> {
    let mut kept: Vec<Point> = Vec::new();
    for (i, p) in points.iter().enumerate() {
        let last = i + 1 == points.len();
        match kept.last() {
            None => kept.push(*p),
            Some(k) if k.distance(*p) >= min && k.distance(*p) > 0.0 => kept.push(*p),
            Some(k) if last && kept.len() > 1 && k.distance(*p) > 0.0 => {
                let n = kept.len();
                kept[n - 1] = *p;
            }
            Some(k) if last && k.distance(*p) > 0.0 => kept.push(*p),
            _ => {}
        }
    }
    if looped && kept.len() > 2 && kept[kept.len() - 1].distance(kept[0]) < min.max(0.5) {
        kept.pop();
    }
    kept
}

/// A path along points at constant speed.
#[derive(Clone, Debug)]
pub struct Path {
    points: Vec<Point>,
    /// Metres from the start to each point (and, for a loop, back to the
    /// first: one more).
    along: Vec<f32>,
    pub total: f32,
    pub looped: bool,
}

/// Where on a path: the place, the heading, the segment (0-based), metres
/// along the lap, laps done, and whether a one-way path is at its end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnPath {
    pub x: f32,
    pub y: f32,
    pub z: Option<f32>,
    pub heading: f32,
    pub segment: usize,
    pub along: f32,
    pub laps: u32,
    pub ended: bool,
}

impl Path {
    pub fn new(points: &[Point], looped: bool) -> Path {
        let mut along = vec![0.0];
        let mut ring = points.to_vec();
        if looped && !points.is_empty() {
            ring.push(points[0]);
        }
        for w in ring.windows(2) {
            along.push(along.last().unwrap() + w[0].distance(w[1]).max(0.01));
        }
        let total = *along.last().unwrap();
        Path { points: ring, along, total, looped }
    }

    /// The segments (a loop's way back counted).
    pub fn segments(&self) -> usize {
        self.points.len() - 1
    }

    /// Where the path is `metres` from its start.
    pub fn at(&self, metres: f32) -> OnPath {
        let metres = metres.max(0.0);
        let (laps, d, ended) = if self.looped {
            ((metres / self.total) as u32, metres % self.total, false)
        } else if metres >= self.total {
            (0, self.total, true)
        } else {
            (0, metres, false)
        };
        let k = self.along.partition_point(|a| *a <= d).clamp(1, self.points.len() - 1) - 1;
        let (a, b) = (self.points[k], self.points[k + 1]);
        let f = ((d - self.along[k]) / (self.along[k + 1] - self.along[k])).clamp(0.0, 1.0);
        let z = match (a.z, b.z) {
            (Some(za), Some(zb)) => Some(za + (zb - za) * f),
            _ => None,
        };
        OnPath {
            x: a.x + (b.x - a.x) * f,
            y: a.y + (b.y - a.y) * f,
            z,
            heading: heading(a.xy(), b.xy()),
            segment: k,
            along: d,
            laps,
            ended,
        }
    }
}

/// One recorder line: seconds since the recording started, the place, the
/// heading of travel since the last line (none for the first), what the
/// player was in, the speed in m/s, the vehicle's model value as
/// GET_ENTITY_MODEL gives it, and how far the ground under the player is
/// below (a boat shows the water's depth; none where no ground was found).
#[allow(clippy::too_many_arguments)]
pub fn record_line(
    seconds: f64,
    at: (f32, f32, f32),
    heading: Option<f32>,
    vehicle: bool,
    speed: f32,
    model: Option<u64>,
    below: Option<f32>,
) -> String {
    let heading = heading.map_or("-".to_owned(), |h| format!("{h:.0}"));
    let model = model.map_or("-".to_owned(), |m| format!("{m:#018x}"));
    let below = below.map_or("-".to_owned(), |b| format!("{b:.1}"));
    format!(
        "{seconds:.1} {:.1} {:.1} {:.1} {heading} {} {speed:.1} {model} {below}",
        at.0,
        at.1,
        at.2,
        if vehicle { IN_VEHICLE } else { ON_FOOT }
    )
}

/// The column names the recorder writes over its lines.
pub const RECORD_COLUMNS: &str = "# seconds x y z heading in speed_m_s model below_m";

/// The header the recorder writes before its first line: a route as it
/// stands, the mode guessed from the first line (on foot: a low flight on
/// foot; in a vehicle with water under it: a boat; else a drive).
pub fn record_header(build: &str, vehicle: bool, below: Option<f32>, z: f32) -> String {
    let (mode, vehicle_, extra) = if !vehicle {
        ("flight", "none", "height   0\nspeed    3\nsweep    yes\n")
    } else if below.is_none_or(|b| b > 3.0) && z.abs() < 6.0 {
        ("boat", "current", "")
    } else {
        ("drive", "current", "")
    };
    format!(
        "# A bench route recorded by VICTORY_BENCH_ROUTE_RECORD ({build}); run it with\n\
         # VICTORY_BENCH_ROUTE=file:<this file>. The mode is a guess from the first line: check it.\n\
         # The keys: see D:\\victory-runs\\listabi\\BENCH-ROUTES.md, \"Routes from a file\".\n\
         mode     {mode}\nvehicle  {vehicle_}\n{extra}time     12:00\nweather  sunny\nloop     no\nend      restart\n{RECORD_COLUMNS}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: f32, y: f32) -> Point {
        Point { x, y, z: None }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn a_route_file_reads_its_header_and_points() {
        let text = "# Key Lento to Vice City\nname KeyLento-VC\nmode drive\nvehicle current\ntime 6:30\nweather Rain\nloop no\n\
                    end restart\nspeed 25\nthin 0\nreach 20\n-100 0\n-100 500 12.5 # a comment\n\
                    4.0 -100.0 1000.0 13.0 0 vehicle 20.1 0x2c2aed8cdc208c27 0.6\n";
        let plan = parse(text, "ignored").unwrap();
        assert_eq!(plan.name, "keylento-vc");
        assert_eq!((plan.mode, plan.vehicle, plan.hour, plan.minute), (Mode::Drive, Vehicle::Current, 6, 30));
        assert_eq!(plan.weather.as_deref(), Some("rain"));
        assert_eq!((plan.looped, plan.at_end, plan.speed, plan.reach, plan.sweep), (false, AtEnd::Restart, 25.0, 20.0, false));
        assert_eq!(plan.points, vec![p(-100.0, 0.0), Point { x: -100.0, y: 500.0, z: Some(12.5) }, Point { x: -100.0, y: 1000.0, z: Some(13.0) }]);
        assert_eq!(plan.read, 3);
        assert!(close(plan.length(), 1000.0));
        assert_eq!(plan.weather_or(&("sunny".into(), 1)), ("rain".to_owned(), joaat(b"rain")));
    }

    #[test]
    fn a_route_file_has_defaults_per_mode() {
        let plan = parse("mode flight\n0 0\n0 100\n", "Beach Walk!").unwrap();
        assert_eq!(plan.name, "beachwalk");
        assert_eq!((plan.vehicle, plan.hour, plan.looped, plan.at_end, plan.sweep), (Vehicle::Key(BLISTA), 12, true, AtEnd::Stay, true));
        assert_eq!((plan.speed, plan.height, plan.thin, plan.weather.clone()), (30.0, HEIGHT, 10.0, None));
        assert_eq!(plan.weather_or(&("sunny".into(), 7)), ("sunny".to_owned(), 7));
        let boat = parse("mode boat\n0 0\n0 100\n", "b").unwrap();
        assert_eq!((boat.vehicle, boat.speed, boat.thin, boat.sweep), (Vehicle::Current, 20.0, 60.0, false));
        assert_eq!(parse("mode flight\nvehicle 0x1d2791cee56c976b\n0 0\n0 50\n", "k").unwrap().vehicle, Vehicle::Key(0x1d27_91ce_e56c_976b));
        assert_eq!(parse("mode flight\nvehicle none\n0 0\n0 50\n", "k").unwrap().vehicle, Vehicle::None);
        assert_eq!(default_name(""), "file");
    }

    #[test]
    fn a_route_file_that_is_wrong_says_where() {
        let bad = |text: &str| parse(text, "x").unwrap_err();
        assert!(bad("0 0\n1 1\n").contains("no mode line"));
        assert!(bad("mode walk\n0 0\n0 50\n").contains("line 1: mode walk: no walking task"));
        assert!(bad("mode drive\nvehicle none\n0 0\n0 500\n").contains("needs a vehicle"));
        assert!(bad("mode flight\nvehicle infernus\n0 0\n0 50\n").starts_with("line 2: vehicle \"infernus\": only current"));
        assert!(bad("mode flight\ntime 25\n0 0\n0 50\n").starts_with("line 2: \"25\" is not a time"));
        assert!(bad("mode flight\n0 0 0 0\n0 50\n").starts_with("line 2: a point is x y"));
        assert!(bad("mode flight\n0 nan\n").starts_with("line 2: \"nan\" is not a number"));
        assert!(bad("mode flight\n0 30000\n0 0\n").contains("off the map"));
        assert!(bad("mode flight\ncolour red\n").starts_with("line 2: unknown key \"colour\""));
        assert!(bad("mode flight\nloop maybe\n").contains("is not yes or no"));
        assert!(bad("mode flight\n0 0\n0 0\n").contains("1 points after thinning (2 read"));
        assert!(bad("mode flight\nspeed\n").contains("speed needs a value"));
    }

    #[test]
    fn close_points_are_thinned() {
        let line: Vec<Point> = (0..=10).map(|i| p(0.0, i as f32 * 4.0)).collect();
        // Every 4 m, thinned to 10 m: 0, 12, 24, 36, then the last (40)
        // instead of a kept one too close to it.
        let kept = thin_points(&line, 10.0, false);
        assert_eq!(kept.iter().map(|q| q.y).collect::<Vec<_>>(), vec![0.0, 12.0, 24.0, 40.0]);
        // Nothing left out at 0; at more than the whole length, the ends.
        assert_eq!(thin_points(&line, 0.0, false).len(), 11);
        assert_eq!(thin_points(&line, 100.0, false), vec![p(0.0, 0.0), p(0.0, 40.0)]);
        // A loop that ends where it began: its last point dropped.
        let ring = [p(0.0, 0.0), p(100.0, 0.0), p(100.0, 100.0), p(0.0, 3.0)];
        assert_eq!(thin_points(&ring, 10.0, true).len(), 3);
        assert_eq!(thin_points(&ring, 10.0, false).len(), 4);
        // Repeats of one place (a stop at a light) count once.
        let stop = [p(0.0, 0.0), p(0.0, 0.0), p(0.0, 0.0)];
        assert_eq!(thin_points(&stop, 0.0, false), vec![p(0.0, 0.0)]);
        // z counts where both have it.
        let up = [Point { x: 0.0, y: 0.0, z: Some(0.0) }, Point { x: 0.0, y: 0.0, z: Some(20.0) }];
        assert_eq!(thin_points(&up, 10.0, false).len(), 2);
    }

    #[test]
    fn the_path_goes_along_the_points() {
        let pts = [Point { x: 0.0, y: 0.0, z: Some(0.0) }, Point { x: 0.0, y: 100.0, z: Some(10.0) }, Point { x: -100.0, y: 100.0, z: Some(10.0) }];
        let one = Path::new(&pts, false);
        assert!(close(one.total, 100.0f32.hypot(10.0) + 100.0));
        assert_eq!(one.segments(), 2);
        let a = one.at(50.0);
        assert!(close(a.x, 0.0) && a.y > 49.0 && a.y < 50.0 && close(a.heading, 0.0) && a.segment == 0 && !a.ended);
        assert!(a.z.is_some_and(|z| z > 4.9 && z < 5.0));
        let b = one.at(150.0);
        assert_eq!(b.segment, 1);
        assert!(close(b.heading, 90.0) && close(b.y, 100.0));
        let end = one.at(1000.0);
        assert!(end.ended && close(end.x, -100.0) && end.laps == 0);
        // A loop comes back to the first point and around again.
        let ring = Path::new(&[p(0.0, 0.0), p(100.0, 0.0), p(100.0, 100.0)], true);
        assert!(close(ring.total, 200.0 + 100.0 * 2f32.sqrt()));
        assert_eq!(ring.segments(), 3);
        let back = ring.at(250.0);
        assert_eq!(back.segment, 2);
        assert!(back.z.is_none() && !back.ended);
        let again = ring.at(ring.total + 50.0);
        assert!(again.laps == 1 && close(again.x, 50.0) && close(again.along, 50.0));
        assert!(close(ring.at(-5.0).x, 0.0));
    }

    #[test]
    fn the_recorder_writes_lines_a_route_reads() {
        let line = record_line(4.0, (-2556.04, 6948.0, 12.34), Some(-120.4), true, 13.37, Some(BLISTA), Some(0.62));
        assert_eq!(line, "4.0 -2556.0 6948.0 12.3 -120 vehicle 13.4 0x2c2aed8cdc208c27 0.6");
        let first = record_line(0.0, (1.0, 2.0, 3.0), None, false, 0.0, None, None);
        assert_eq!(first, "0.0 1.0 2.0 3.0 - foot 0.0 - -");
        // The header and its lines are a route as they stand.
        let text = format!("{}{first}\n{line}\n", record_header("game build 1.0.2.1", false, Some(0.9), 3.0));
        let plan = parse(&text, "beach").unwrap();
        assert_eq!((plan.mode, plan.vehicle, plan.height, plan.speed, plan.looped, plan.at_end), (Mode::Flight, Vehicle::None, 0.0, 3.0, false, AtEnd::Restart));
        assert_eq!(plan.points[1], Point { x: -2556.0, y: 6948.0, z: Some(12.3) });
        // The mode guessed: in a car on the road, in a boat over water.
        assert!(record_header("b", true, Some(0.6), 12.0).contains("mode     drive"));
        assert!(record_header("b", true, Some(8.0), 0.4).contains("mode     boat"));
        assert!(record_header("b", true, None, 0.4).contains("mode     boat"));
    }
}
