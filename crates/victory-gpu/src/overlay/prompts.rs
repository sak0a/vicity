//! On-foot control reference drawn by the presenter. Input polling publishes
//! only a device family. Bindings are immutable for the life of a game run.
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    parse_mode(&std::env::var("VICTORY_ACTION_PROMPTS").unwrap_or_default())
});

fn parse_mode(value: &str) -> Mode {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Mode::Auto,
        "keys" => Mode::Fixed(Style::Keys),
        "playstation" => Mode::Fixed(Style::PlayStation),
        "xbox" => Mode::Fixed(Style::Xbox),
        "" | "off" | "0" => Mode::Off,
        _ => {
            tracing::warn!(value, "unknown VICTORY_ACTION_PROMPTS setting");
            Mode::Off
        }
    }
}

static LAST: AtomicU8 = AtomicU8::new(Style::Keys as u8);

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
    selected(&MODE, LAST.load(Ordering::Relaxed))
}

fn selected(mode: &Mode, last: u8) -> Option<Style> {
    match *mode {
        Mode::Off => None,
        Mode::Fixed(style) => Some(style),
        Mode::Auto => Some(match last {
            v if v == Style::Keys as u8 => Style::Keys,
            v if v == Style::PlayStation as u8 => Style::PlayStation,
            _ => Style::Xbox,
        }),
    }
}

#[cfg(test)]
#[test]
fn prompt_modes_select_the_displayed_family() {
    let last = Style::Keys as u8;
    assert_eq!(selected(&parse_mode(" AuTo "), last), Some(Style::Keys));
    assert_eq!(selected(&parse_mode("playstation"), last), Some(Style::PlayStation));
    assert_eq!(selected(&parse_mode("xbox"), last), Some(Style::Xbox));
    assert_eq!(selected(&parse_mode("keys"), Style::Xbox as u8), Some(Style::Keys));
    assert_eq!(selected(&parse_mode(""), last), None);
}
