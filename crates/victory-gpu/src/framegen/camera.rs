//! Frame generation's camera: the title's own camera pose for FSR 4's prepare
//! pass (`VICTORY_FRAMEGEN_CAMERA`, on unless `0`), and the camera cuts found
//! from it (`VICTORY_FRAMEGEN_CUTS`, on unless `0`).
//!
//! FSR frame generation 4.0.2 takes the camera's position and its right, up
//! and forward axes in world space with each prepare pass (AMD,
//! frame-interpolation-ml.md: "Failing to specify these fields or providing
//! incorrect or low-precision values may result in incorrect rendering").
//! The title's FSR dispatch has none of them (its near and far planes, field
//! of view and frame time are its own and go on as they are). The pose is read
//! where the title has it: the constants of its full-screen velocity pass, a
//! draw of three vertices with the programs [`VERTEX`] and [`PIXEL`] (title
//! 1.0.2.1), whose root slot 1 table has a constant buffer at dword 8. Of that
//! buffer (480 bytes; the first 52 words are read), as words of 4 bytes:
//!
//! - 0..16: the view rotation (a 4x4 matrix, rows of 4);
//! - 16..32: the projection, row-vector convention: 16 and 21 the x and y
//!   scales (21 is `1 / tan(fov_y / 2)`), 24 and 25 the jitter in clip space,
//!   27 is -1 (w = -z) and 31 is 0;
//! - 32..48: the inverse of the view rotation, whose rows are the camera's
//!   right, up and backward axes in world space;
//! - 48..52: the camera's position in world space, then 1.
//!
//! After the method of the r-vicelite fork (`framegen/camera.rs`), done here
//! without its helpers: the buffer is read when the draw is recorded
//! ([`record`], `crate::host::read_into`, which is safe while title memory is
//! remapped), checked (finite, the inverse the transpose of the rotation, the
//! axes orthonormal, a field of view in a sane range, a position in the world)
//! and kept with the jitter it was drawn with. The prepare pass of an upscale
//! takes the newest one of its render size and jitter ([`for_prepare`]): the
//! jitter changes every frame, so that pairs the pose with its own frame even
//! where lists are translated out of order. A frame without one keeps the last
//! pose for a few prepares, then the fixed pose of before (said once).
//!
//! A cut ([`Cuts`]): the camera jumps (moved further, turned or zoomed more in
//! one frame than it can) or the pose comes or goes. The prepare pass is then
//! sent with `reset`, so the frame generated before that frame is not made
//! from the frames on both sides of the cut.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The velocity pass's programs (title 1.0.2.1), as `crate::pipeline` names
/// shaders (the first 8 bytes of their BLAKE3).
pub(crate) const VERTEX: &str = "4adcfeaa24ae6450";
pub(crate) const PIXEL: &str = "9ab96b7a002d6ac8";

/// The words read of the velocity pass's constants.
const WORDS: usize = 52;

/// A camera pose in world space, in the title's units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pose {
    pub(crate) position: [f32; 3],
    pub(crate) right: [f32; 3],
    pub(crate) up: [f32; 3],
    pub(crate) forward: [f32; 3],
}

impl Pose {
    /// What the prepare pass was given before (`VICTORY_FRAMEGEN_CAMERA=0`,
    /// and frames without the title's).
    pub(crate) const FIXED: Pose = Pose {
        position: [0.0; 3],
        right: [1.0, 0.0, 0.0],
        up: [0.0, 1.0, 0.0],
        forward: [0.0, 0.0, 1.0],
    };
}

/// What one velocity pass gave.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    pose: Pose,
    /// Its viewport's size.
    viewport: [f32; 2],
    /// The projection's jitter, in clip space.
    offset: [f32; 2],
    /// The vertical field of view of its projection, radians.
    fov: f32,
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn vec3(words: &[f32; WORDS], at: usize) -> [f32; 3] {
    [words[at], words[at + 1], words[at + 2]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Orthonormal within this much (each dot product).
const ORTHONORMAL: f32 = 2e-3;
/// Vertical fields of view taken, radians (about 3 to 172 degrees).
const FOV_RANGE: (f32, f32) = (0.05, 3.0);
/// Positions further from the world's origin are not taken (title units).
const FARTHEST: f32 = 1.0e6;

/// The pose of a velocity pass's constants, or why they are not taken.
fn decode(words: &[f32; WORDS], viewport: [f32; 2]) -> Result<Sample, &'static str> {
    if !words.iter().all(|w| w.is_finite()) {
        return Err("a value that is not a finite number");
    }
    if !viewport.iter().all(|&v| v.is_finite() && v > 0.0) {
        return Err("no viewport");
    }
    if words[16] <= 0.0 || words[21] <= 0.0 || words[27] != -1.0 || words[31] != 0.0 || words[51] != 1.0 {
        return Err("not the projection and position the layout has");
    }
    let fov = 2.0 * (1.0 / words[21]).atan();
    if !(FOV_RANGE.0..=FOV_RANGE.1).contains(&fov) {
        return Err("a field of view outside 0.05 to 3 radians");
    }
    // The rows of the inverse rotation are the camera's axes in the world:
    // orthonormal, and the inverse is the rotation's transpose.
    let axes = [vec3(words, 32), vec3(words, 36), vec3(words, 40)];
    for (i, axis) in axes.iter().enumerate() {
        for (j, other) in axes.iter().enumerate() {
            let expected = if i == j { 1.0 } else { 0.0 };
            if (dot(*axis, *other) - expected).abs() > ORTHONORMAL {
                return Err("camera axes that are not orthonormal");
            }
            if (axis[j] - words[j * 4 + i]).abs() > ORTHONORMAL {
                return Err("a rotation whose inverse is not its transpose");
            }
        }
    }
    let position = vec3(words, 48);
    if dot(position, position) > FARTHEST * FARTHEST {
        return Err("a position outside the world");
    }
    Ok(Sample {
        pose: Pose {
            position,
            right: axes[0],
            up: axes[1],
            // (The view looks down its -z: the third row is backward.)
            forward: axes[2].map(|v| -v),
        },
        viewport,
        offset: [words[24], words[25]],
        fov,
    })
}

impl Sample {
    /// Whether it was drawn for an upscale of `render` with `jitter` (pixels):
    /// its viewport that size, and its jitter (clip space, either sign) the
    /// same within 0.015 pixels.
    fn matches(&self, render: [u32; 2], jitter: [f32; 2]) -> bool {
        (0..2).all(|axis| {
            let extent = render[axis] as f32;
            let pixels = self.offset[axis].abs() * extent * 0.5;
            (self.viewport[axis] - extent).abs() < 0.5 && (pixels - jitter[axis].abs()).abs() < 0.015
        })
    }
}

/// Velocity passes recorded and not taken yet, oldest first.
static RECENT: Mutex<VecDeque<Sample>> = Mutex::new(VecDeque::new());
/// How many are kept (a few frames' worth: lists may be translated ahead).
const KEPT: usize = 8;

/// The newest of `recent` drawn for this upscale; it and the older ones go.
fn take_from(recent: &mut VecDeque<Sample>, render: [u32; 2], jitter: [f32; 2]) -> Option<Sample> {
    let at = recent.iter().rposition(|s| s.matches(render, jitter))?;
    let sample = recent[at];
    recent.drain(..=at);
    Some(sample)
}

/// `VICTORY_FRAMEGEN_CAMERA`: the title's pose for the prepare pass (on
/// unless `0`; A/B-able in diagnostics builds).
pub(crate) fn on() -> bool {
    crate::toggled!("VICTORY_FRAMEGEN_CAMERA")
}

/// `VICTORY_FRAMEGEN_CUTS`: a prepare pass at a camera cut resets frame
/// generation (on unless `0`; A/B-able in diagnostics builds).
fn cuts_on() -> bool {
    crate::toggled!("VICTORY_FRAMEGEN_CUTS")
}

/// Whether velocity passes are read now: frame generation is on, with FSR 4's
/// prepare pass (the one with a camera), and the switch.
pub(crate) fn wanted() -> bool {
    super::API.get().is_some() && super::PREPARE_V2.load(Relaxed) && crate::live::FRAMEGEN.get() && on()
}

/// Whether `p` is the title's velocity pass.
pub(crate) fn is_velocity_pass(p: &crate::pipeline::host::HostPipeline) -> bool {
    let has = |hash: &str| p.stages.iter().any(|s| s.shader.hash == hash);
    has(VERTEX) && has(PIXEL)
}

/// Counts since the last frame generation line: prepares given the title's
/// pose, the last one held, the fixed one; cuts; velocity passes whose
/// constants were not taken; prepares whose title field of view is not the
/// velocity pass's.
static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const TITLE: usize = 0;
const HELD: usize = 1;
const FIXED: usize = 2;
const CUTS: usize = 3;
const REJECTED: usize = 4;
const FOV_OFF: usize = 5;

/// [`COUNTS`], each set back to 0.
pub(crate) fn take_counts() -> [u64; 6] {
    std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed))
}

/// At a draw of the velocity pass (when [`wanted`]): its constants at
/// `address` (`size` bytes), its viewport's size.
pub(crate) fn record(address: u64, size: u32, viewport: [f32; 2]) {
    let mut bytes = [0u8; WORDS * 4];
    if address == 0 || (size as usize) < bytes.len() || !crate::host::read_into(address as *const u8, &mut bytes) {
        COUNTS[REJECTED].fetch_add(1, Relaxed);
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                address = format_args!("{address:#x}"),
                size,
                "FidelityFX frame generation: the velocity pass's constants could not be read; frames without them keep the fixed camera"
            )
        });
        return;
    }
    let words: [f32; WORDS] = std::array::from_fn(|i| {
        f32::from_le_bytes([bytes[i * 4], bytes[i * 4 + 1], bytes[i * 4 + 2], bytes[i * 4 + 3]])
    });
    match decode(&words, viewport) {
        Ok(sample) => {
            let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
            if recent.len() >= KEPT {
                recent.pop_front();
            }
            recent.push_back(sample);
        }
        Err(why) => {
            COUNTS[REJECTED].fetch_add(1, Relaxed);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    why,
                    size,
                    "FidelityFX frame generation: the velocity pass's constants did not pass the checks (said once); frames without a pose that did keep the fixed camera"
                )
            });
        }
    }
}

/// Where a prepare pass's pose came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// This frame's velocity pass.
    Title,
    /// The last one's, held over a frame without one.
    Held,
    /// The fixed pose of before.
    Fixed,
}

/// Why a prepare pass resets frame generation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Cut {
    /// The camera moved this far (title units) in one frame.
    Moved(f32),
    /// It turned this far (degrees) in one frame.
    Turned(f32),
    /// Its field of view changed by this factor in one frame.
    Zoomed(f32),
    /// The title's pose was lost: the fixed one from here.
    Lost,
    /// The title's pose is back after the fixed one.
    Found,
}

/// The thresholds of a cut, for a frame of `ms` milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Limits {
    /// Moved further than this in a frame (title units: metres) plus
    /// [`SPEED`] times the frame's time.
    pub(crate) metres: f32,
    /// Turned further than this in a frame (degrees) plus [`TURNING`] times
    /// the frame's time.
    pub(crate) degrees: f32,
    /// The field of view changed by more than this factor in a frame.
    pub(crate) zoom: f32,
}

/// Fastest the camera is taken to move, metres a second (about 290 km/h).
const SPEED: f32 = 80.0;
/// Fastest it is taken to turn, degrees a second.
const TURNING: f32 = 360.0;
/// Frame times longer than this count as this (a hitch is not a licence to
/// jump anywhere).
const LONGEST_FRAME_S: f32 = 0.25;

impl Limits {
    pub(crate) const DEFAULT: Limits = Limits { metres: 2.0, degrees: 30.0, zoom: 1.25 };

    /// `VICTORY_FRAMEGEN_CUT_METERS` and `VICTORY_FRAMEGEN_CUT_DEGREES` in
    /// place of the defaults (read once).
    fn asked() -> Limits {
        static LIMITS: std::sync::OnceLock<Limits> = std::sync::OnceLock::new();
        *LIMITS.get_or_init(|| {
            let read = |name: &str, default: f32| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.trim().parse::<f32>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(default)
            };
            Limits {
                metres: read("VICTORY_FRAMEGEN_CUT_METERS", Limits::DEFAULT.metres),
                degrees: read("VICTORY_FRAMEGEN_CUT_DEGREES", Limits::DEFAULT.degrees),
                zoom: Limits::DEFAULT.zoom,
            }
        })
    }
}

/// Finds camera cuts from one prepare pass's camera to the next.
#[derive(Default)]
pub(crate) struct Cuts {
    /// The last prepare's pose and field of view (radians); `None`: the fixed
    /// pose.
    last: Option<(Pose, f32)>,
    /// A pose of the title's was seen (before it, nothing comes or goes).
    seen: bool,
}

impl Cuts {
    /// The cut between the last prepare and this one, whose camera is `now`
    /// (pose and vertical field of view; `None`: the fixed pose) after a
    /// frame of `ms` milliseconds.
    pub(crate) fn observe(&mut self, now: Option<(Pose, f32)>, ms: f32, limits: Limits) -> Option<Cut> {
        let last = std::mem::replace(&mut self.last, now);
        let seen = self.seen;
        self.seen = seen || now.is_some();
        let ((before, fov_before), (after, fov_after)) = match (last, now) {
            (Some(a), Some(b)) => (a, b),
            (Some(_), None) => return Some(Cut::Lost),
            (None, Some(_)) if seen => return Some(Cut::Found),
            _ => return None,
        };
        let seconds = if ms.is_finite() { (ms / 1000.0).clamp(0.0, LONGEST_FRAME_S) } else { 0.0 };
        let moved = dot(sub(after.position, before.position), sub(after.position, before.position)).sqrt();
        if moved > limits.metres + SPEED * seconds {
            return Some(Cut::Moved(moved));
        }
        let turned = dot(before.forward, after.forward).clamp(-1.0, 1.0).acos().to_degrees();
        if turned > limits.degrees + TURNING * seconds {
            return Some(Cut::Turned(turned));
        }
        if fov_before > 0.0 && fov_after > 0.0 {
            let zoom = (fov_after / fov_before).max(fov_before / fov_after);
            if zoom > limits.zoom {
                return Some(Cut::Zoomed(zoom));
            }
        }
        None
    }
}

/// Prepares a frame without a velocity pass keeps the last pose for.
const HOLD: u32 = 3;
/// Prepares in a row without the title's pose before a warning.
const WARN_AFTER: u32 = 120;

/// The camera of the prepare passes so far.
#[derive(Default)]
struct Follow {
    last: Option<Sample>,
    held: u32,
    misses: u32,
    cuts: Cuts,
}

static FOLLOW: Mutex<Option<Follow>> = Mutex::new(None);

/// What a prepare pass is given.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Given {
    pub(crate) pose: Pose,
    pub(crate) source: Source,
    /// A cut since the last prepare pass (with `VICTORY_FRAMEGEN_CUTS`).
    pub(crate) cut: Option<Cut>,
}

/// The camera of the prepare pass for an upscale of `render` with `jitter`
/// (pixels), whose dispatch gave the vertical field of view `fov` (radians)
/// and the frame time `ms`.
pub(crate) fn for_prepare(render: [u32; 2], jitter: [f32; 2], fov: f32, ms: f32) -> Given {
    let found = take_from(&mut RECENT.lock().unwrap_or_else(|e| e.into_inner()), render, jitter);
    let mut guard = FOLLOW.lock().unwrap_or_else(|e| e.into_inner());
    let follow = guard.get_or_insert_with(Follow::default);
    // (The title's pose after held ones is compared over the frames since.)
    let frames = (follow.held + 1) as f32;
    let (pose, source) = match (found, follow.last) {
        (Some(sample), _) => {
            follow.last = Some(sample);
            (follow.held, follow.misses) = (0, 0);
            first_pose(&sample, fov);
            if (sample.fov - fov).abs() > 0.02 {
                COUNTS[FOV_OFF].fetch_add(1, Relaxed);
            }
            (Some(sample.pose), Source::Title)
        }
        (None, Some(last)) if follow.held < HOLD => {
            follow.held += 1;
            (Some(last.pose), Source::Held)
        }
        (None, _) => {
            follow.last = None;
            follow.misses += 1;
            if follow.misses == WARN_AFTER {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::warn!(
                        prepares = WARN_AFTER,
                        ?render,
                        ?jitter,
                        "FidelityFX frame generation: no velocity pass of the title matched the upscales for a while (said once); they keep the fixed camera"
                    )
                });
            }
            (None, Source::Fixed)
        }
    };
    COUNTS[match source {
        Source::Title => TITLE,
        Source::Held => HELD,
        Source::Fixed => FIXED,
    }]
    .fetch_add(1, Relaxed);
    let ms = if source == Source::Title { ms * frames } else { ms };
    let cut = if cuts_on() { follow.cuts.observe(pose.map(|p| (p, fov)), ms, Limits::asked()) } else { None };
    if cut.is_some() {
        COUNTS[CUTS].fetch_add(1, Relaxed);
    }
    Given { pose: pose.unwrap_or(Pose::FIXED), source, cut }
}

/// Cut lines said at most (the counts go on in the frame generation line).
const CUT_LINES: u64 = 300;

/// Says the cut found at prepare pass `frame`, whose pose is `pose`.
pub(crate) fn say_cut(frame: u64, cut: Cut, pose: Pose) {
    static LINES: AtomicU64 = AtomicU64::new(0);
    let line = LINES.fetch_add(1, Relaxed);
    if line >= CUT_LINES {
        return;
    }
    let (reason, by) = match cut {
        Cut::Moved(metres) => ("moved (metres)", metres),
        Cut::Turned(degrees) => ("turned (degrees)", degrees),
        Cut::Zoomed(factor) => ("zoomed (factor of the field of view)", factor),
        Cut::Lost => ("the title's camera was lost (fixed from here)", 0.0),
        Cut::Found => ("the title's camera is back", 0.0),
    };
    tracing::info!(
        frame,
        reason,
        by,
        position = ?pose.position,
        forward = ?pose.forward,
        "FidelityFX frame generation: camera cut, history reset"
    );
    if line + 1 == CUT_LINES {
        tracing::info!(lines = CUT_LINES, "FidelityFX frame generation: no more camera cut lines this run (they are counted in the frame generation line)");
    }
}

/// Says once what the first pose of the title's was, and the field of view
/// of its projection beside the dispatch's.
fn first_pose(sample: &Sample, fov: f32) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let limits = Limits::asked();
        tracing::info!(
            position = ?sample.pose.position,
            right = ?sample.pose.right,
            up = ?sample.pose.up,
            forward = ?sample.pose.forward,
            fov_of_the_velocity_pass = sample.fov,
            fov_of_the_dispatch = fov,
            cuts = cuts_on(),
            cut_metres = limits.metres,
            cut_degrees = limits.degrees,
            "FidelityFX frame generation: the prepare pass is given the title's camera from its velocity pass (VICTORY_FRAMEGEN_CAMERA; VICTORY_FRAMEGEN_CUTS)"
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A velocity pass's constants: the rotation, a projection for 1920x1080
    /// with a jitter, its inverse rotation and a position.
    fn words() -> [f32; WORDS] {
        let mut words = [0.0; WORDS];
        words[..16].copy_from_slice(&[
            0.0, -1.0, 0.0, 0.0,
            1.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ]);
        words[16] = 1.2;
        words[21] = 2.0;
        words[24] = -0.5 / 1920.0;
        words[25] = 0.75 / 1080.0;
        words[27] = -1.0;
        words[32..48].copy_from_slice(&[
            0.0, 1.0, 0.0, 0.0,
            -1.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ]);
        words[48..].copy_from_slice(&[20.0, 40.0, -10.0, 1.0]);
        words
    }

    const SIZE: [f32; 2] = [1920.0, 1080.0];

    #[test]
    fn the_pose_is_the_inverse_rotation_and_the_position() {
        let sample = decode(&words(), SIZE).unwrap();
        assert_eq!(sample.pose.position, [20.0, 40.0, -10.0]);
        assert_eq!(sample.pose.right, [0.0, 1.0, 0.0]);
        assert_eq!(sample.pose.up, [-1.0, 0.0, 0.0]);
        assert_eq!(sample.pose.forward, [-0.0, -0.0, -1.0]);
        assert!((sample.fov - 2.0 * 0.5f32.atan()).abs() < 1e-6);
    }

    #[test]
    fn constants_that_are_not_a_pose_are_refused() {
        let refused = |change: &dyn Fn(&mut [f32; WORDS])| {
            let mut w = words();
            change(&mut w);
            decode(&w, SIZE).is_err()
        };
        // The inverse not the rotation's transpose.
        assert!(refused(&|w| w[4] = -1.0));
        // Axes not orthonormal (scaled).
        assert!(refused(&|w| {
            w[33] = 1.1;
            w[4] = 1.1;
        }));
        assert!(refused(&|w| w[40] = f32::NAN));
        assert!(refused(&|w| w[48] = f32::INFINITY));
        assert!(refused(&|w| w[27] = 1.0));
        assert!(refused(&|w| w[51] = 0.0));
        assert!(refused(&|w| w[48] = 5.0e6));
        // A field of view of about 179.9 degrees, and one of 0.01 degrees.
        assert!(refused(&|w| w[21] = 0.001));
        assert!(refused(&|w| w[21] = 10000.0));
        assert!(refused(&|w| w[21] = -2.0));
        assert!(decode(&words(), [0.0, 1080.0]).is_err());
        // Slightly off axes from rounding are taken.
        assert!(!refused(&|w| w[32] = 1e-4));
    }

    #[test]
    fn a_prepare_takes_the_newest_pass_of_its_size_and_jitter() {
        let jitter = [0.25, -0.375];
        let mut w = words();
        w[24] = 2.0 * 0.25 / 1920.0;
        w[25] = 2.0 * 0.375 / 1080.0;
        let this = decode(&w, SIZE).unwrap();
        let mut other_frame = this;
        other_frame.offset = [0.1, 0.1];
        let mut newer_same = this;
        newer_same.pose.position[0] += 1.0;
        let mut recent: VecDeque<Sample> = [other_frame, this, newer_same, other_frame].into_iter().collect();
        assert_eq!(take_from(&mut recent, [1920, 1080], jitter), Some(newer_same));
        // It and those before it are gone; a newer one of another frame stays.
        assert_eq!(recent.len(), 1);
        assert_eq!(take_from(&mut recent, [1920, 1080], jitter), None);
        // Another render size, another jitter: none.
        let mut recent: VecDeque<Sample> = [this].into_iter().collect();
        assert_eq!(take_from(&mut recent, [2560, 1440], jitter), None);
        assert_eq!(take_from(&mut recent, [1920, 1080], [0.0, 0.0]), None);
        assert_eq!(take_from(&mut recent, [1920, 1080], [-0.25, 0.375]), Some(this));
    }

    fn at(position: [f32; 3], forward: [f32; 3]) -> Pose {
        Pose { position, forward, ..Pose::FIXED }
    }

    #[test]
    fn cuts_are_jumps_not_motion() {
        let limits = Limits::DEFAULT;
        let fov = 0.9;
        let mut cuts = Cuts::default();
        let ahead = [0.0, 0.0, 1.0];
        assert_eq!(cuts.observe(Some((at([0.0; 3], ahead), fov)), 33.0, limits), None);
        // A car at 200 km/h: 1.8 m in 33 ms.
        assert_eq!(cuts.observe(Some((at([1.8, 0.0, 0.0], ahead), fov)), 33.0, limits), None);
        // Twenty metres in a frame.
        assert!(matches!(cuts.observe(Some((at([21.8, 0.0, 0.0], ahead), fov)), 33.0, limits), Some(Cut::Moved(m)) if (m - 20.0).abs() < 1e-3));
        // A turn of 10 degrees in a frame is a turn, 90 a cut.
        let ten = [10f32.to_radians().sin(), 0.0, 10f32.to_radians().cos()];
        assert_eq!(cuts.observe(Some((at([21.8, 0.0, 0.0], ten), fov)), 33.0, limits), None);
        assert!(matches!(cuts.observe(Some((at([21.8, 0.0, 0.0], [1.0, 0.0, 0.0]), fov)), 33.0, limits), Some(Cut::Turned(_))));
        // The field of view from 0.9 to 0.58 at once.
        assert!(matches!(cuts.observe(Some((at([21.8, 0.0, 0.0], [1.0, 0.0, 0.0]), 0.58)), 33.0, limits), Some(Cut::Zoomed(_))));
        assert_eq!(cuts.observe(Some((at([21.8, 0.0, 0.0], [1.0, 0.0, 0.0]), 0.57)), 33.0, limits), None);
    }

    #[test]
    fn a_long_frame_allows_more_motion_but_not_any() {
        let limits = Limits::DEFAULT;
        let ahead = [0.0, 0.0, 1.0];
        let mut cuts = Cuts::default();
        cuts.observe(Some((at([0.0; 3], ahead), 0.9)), 33.0, limits);
        // 6 m in a 100 ms frame: 2 + 80 * 0.1 = 10 m allowed.
        assert_eq!(cuts.observe(Some((at([6.0, 0.0, 0.0], ahead), 0.9)), 100.0, limits), None);
        // A hitch of 5 s counts as 0.25 s: 22 m allowed.
        assert!(cuts.observe(Some((at([106.0, 0.0, 0.0], ahead), 0.9)), 5000.0, limits).is_some());
        assert!(cuts.observe(Some((at([206.0, 0.0, 0.0], ahead), 0.9)), f32::NAN, limits).is_some());
    }

    #[test]
    fn the_pose_coming_and_going_is_a_cut_but_not_the_first() {
        let limits = Limits::DEFAULT;
        let mut cuts = Cuts::default();
        assert_eq!(cuts.observe(None, 33.0, limits), None);
        assert_eq!(cuts.observe(Some((Pose::FIXED, 0.9)), 33.0, limits), None);
        assert_eq!(cuts.observe(None, 33.0, limits), Some(Cut::Lost));
        assert_eq!(cuts.observe(None, 33.0, limits), None);
        assert_eq!(cuts.observe(Some((Pose::FIXED, 0.9)), 33.0, limits), Some(Cut::Found));
    }
}
