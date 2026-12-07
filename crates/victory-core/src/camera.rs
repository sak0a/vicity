//! Shared 16:9 horizontal FOV choices for the launcher and overlay.
//! Slot zero is always the default, including for an absent or stale saved value.

pub const FOOT: &[&str] = &[
    "title", "70", "75", "80", "85", "90", "95", "100", "105", "110", "115", "120",
];
pub const VEHICLE: &[&str] = &[
    "follow", "title", "70", "75", "80", "85", "90", "95", "100", "105", "110", "115", "120",
];

pub fn index(values: &[&str], saved: Option<&str>) -> usize {
    values.iter().position(|v| Some(*v) == saved).unwrap_or(0)
}
