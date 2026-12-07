//! On-foot control reference drawn by the presenter. Input polling publishes
//! only a device family. Bindings are immutable for the life of a game run.
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Style {
    Keys,
    PlayStation,
    Xbox,
}

enum Mode {
    Off,
    Auto,
    Fixed(Style),
}

static MODE: LazyLock<Mode> = LazyLock::new(|| {
    if !super::enabled() {
        return Mode::Off;
    }
    match std::env::var("VICTORY_ACTION_PROMPTS").as_deref() {
        Ok("auto") => Mode::Auto,
        Ok("keys") => Mode::Fixed(Style::Keys),
        Ok("playstation") => Mode::Fixed(Style::PlayStation),
        Ok("xbox") => Mode::Fixed(Style::Xbox),
        _ => Mode::Off,
    }
});

static LAST: AtomicU8 = AtomicU8::new(Style::Xbox as u8);

pub struct Prompt {
    pub action: &'static str,
    pub keys: &'static str,
    pub playstation: &'static str,
    pub xbox: &'static str,
}

pub static ACTIONS: OnceLock<Vec<Prompt>> = OnceLock::new();

pub fn enabled() -> bool {
    !matches!(*MODE, Mode::Off)
}

pub fn automatic() -> bool {
    matches!(*MODE, Mode::Auto)
}

pub fn activity(style: Style) {
    LAST.store(style as u8, Ordering::Relaxed);
}

pub(crate) fn style() -> Option<Style> {
    ACTIONS.get()?;
    match *MODE {
        Mode::Off => None,
        Mode::Fixed(style) => Some(style),
        Mode::Auto => Some(match LAST.load(Ordering::Relaxed) {
            v if v == Style::Keys as u8 => Style::Keys,
            v if v == Style::PlayStation as u8 => Style::PlayStation,
            _ => Style::Xbox,
        }),
    }
}
