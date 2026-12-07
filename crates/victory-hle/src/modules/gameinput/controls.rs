//! The keyboard and mouse controls of the stand-in pad: which keys press
//! which pad input. Kept in `%LOCALAPPDATA%\revictory\controls.txt`
//! (`VICTORY_CONTROLS` names another file) as `name=Key,Key` lines, which the
//! launcher's Controls tab writes; read once when the run starts. Shared with
//! the launcher: the key names, the bindings and their defaults.
//!
//! ```text
//! a=Space,Enter
//! b=C,LCtrl,Backspace
//! rt=Mouse1
//! mouse_sens=1.0
//! invert_y=0
//! mouse_look=1
//! ```
//!
//! A binding takes up to [`MAX_KEYS`] keys; an empty value leaves it unbound.
//! A name that is no key keeps that binding's default (with a warning).

use super::{A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, RIGHT, RIGHT_SHOULDER, RIGHT_STICK, UP, VIEW, X, Y};

/// Keys one binding can have.
pub const MAX_KEYS: usize = 3;

/// The mouse buttons as virtual keys: left, right, middle, back, forward
/// (`Mouse1` to `Mouse5`).
pub const MOUSE_BUTTONS: [u8; 5] = [0x01, 0x02, 0x04, 0x05, 0x06];

const SPACE: u8 = 0x20;
const ENTER: u8 = 0x0D;
const ESC: u8 = 0x1B;
const TAB: u8 = 0x09;
const BACKSPACE: u8 = 0x08;
const LSHIFT: u8 = 0xA0;
const LCTRL: u8 = 0xA2;
/// F1 opens the overlay's menu: it is never bound.
const F1: u8 = 0x70;

/// What a binding drives on the pad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Target {
    Button(u32),
    LeftTrigger,
    RightTrigger,
    /// A direction of the left stick: x and y (up positive).
    LeftStick(i8, i8),
    RightStick(i8, i8),
}

/// One pad input the keyboard and mouse can press.
pub struct Binding {
    /// Its name in the file.
    pub name: &'static str,
    /// The pad's input: `A`, `LB`, `D-pad Up`, `Left stick`, ...
    pub pad: &'static str,
    /// What the game does with it on foot.
    pub action: &'static str,
    pub defaults: &'static [u8],
    pub(super) target: Target,
}

const fn bind(name: &'static str, pad: &'static str, action: &'static str, defaults: &'static [u8], target: Target) -> Binding {
    Binding { name, pad, action, defaults, target }
}

/// Every binding, in the file's order. The defaults follow the game's own
/// pad layout on foot, the way PC games put it on the keyboard.
pub const BINDINGS: [Binding; 24] = [
    bind("a", "A", "Jump / Climb", &[SPACE, ENTER], Target::Button(A)),
    bind("b", "B", "Crouch", &[b'C', LCTRL, BACKSPACE], Target::Button(B)),
    bind("x", "X", "Melee", b"R", Target::Button(X)),
    bind("y", "Y", "Interact", b"E", Target::Button(Y)),
    bind("lb", "LB", "Holster", &[TAB], Target::Button(LEFT_SHOULDER)),
    bind("rb", "RB", "Cover", b"Q", Target::Button(RIGHT_SHOULDER)),
    bind("lt", "LT", "Aim", &[0x02], Target::LeftTrigger),
    bind("rt", "RT", "Shoot", &[0x01], Target::RightTrigger),
    bind("l3", "L3", "Run", &[LSHIFT], Target::Button(LEFT_STICK)),
    bind("r3", "R3", "Look behind", &[0x04, b'V'], Target::Button(RIGHT_STICK)),
    bind("view", "View", "Map", b"M", Target::Button(VIEW)),
    bind("menu", "Menu", "Pause", &[ESC], Target::Button(MENU)),
    bind("up", "D-pad Up", "D-pad Up", &[0x26], Target::Button(UP)),
    bind("down", "D-pad Down", "D-pad Down", &[0x28], Target::Button(DOWN)),
    bind("left", "D-pad Left", "D-pad Left", &[0x25], Target::Button(LEFT)),
    bind("right", "D-pad Right", "D-pad Right", &[0x27], Target::Button(RIGHT)),
    bind("move_up", "Left stick", "Move forward", b"W", Target::LeftStick(0, 1)),
    bind("move_down", "Left stick", "Move back", b"S", Target::LeftStick(0, -1)),
    bind("move_left", "Left stick", "Move left", b"A", Target::LeftStick(-1, 0)),
    bind("move_right", "Left stick", "Move right", b"D", Target::LeftStick(1, 0)),
    bind("look_up", "Right stick", "Look up", b"I", Target::RightStick(0, 1)),
    bind("look_down", "Right stick", "Look down", b"K", Target::RightStick(0, -1)),
    bind("look_left", "Right stick", "Look left", b"J", Target::RightStick(-1, 0)),
    bind("look_right", "Right stick", "Look right", b"L", Target::RightStick(1, 0)),
];

/// The binding of the pad's Menu button (its keys also free the mouse).
pub const MENU_BINDING: usize = 11;

/// Key names as the file writes them (virtual key, name); letters and
/// digits are their own names.
const NAMES: &[(u8, &str)] = &[
    (0x01, "Mouse1"),
    (0x02, "Mouse2"),
    (0x04, "Mouse3"),
    (0x05, "Mouse4"),
    (0x06, "Mouse5"),
    (BACKSPACE, "Backspace"),
    (TAB, "Tab"),
    (ENTER, "Enter"),
    (0x10, "Shift"),
    (0x11, "Ctrl"),
    (0x12, "Alt"),
    (0x13, "Pause"),
    (0x14, "CapsLock"),
    (ESC, "Esc"),
    (SPACE, "Space"),
    (0x21, "PgUp"),
    (0x22, "PgDn"),
    (0x23, "End"),
    (0x24, "Home"),
    (0x25, "Left"),
    (0x26, "Up"),
    (0x27, "Right"),
    (0x28, "Down"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x60, "Numpad0"),
    (0x61, "Numpad1"),
    (0x62, "Numpad2"),
    (0x63, "Numpad3"),
    (0x64, "Numpad4"),
    (0x65, "Numpad5"),
    (0x66, "Numpad6"),
    (0x67, "Numpad7"),
    (0x68, "Numpad8"),
    (0x69, "Numpad9"),
    (0x6A, "NumpadMultiply"),
    (0x6B, "NumpadAdd"),
    (0x6D, "NumpadSubtract"),
    (0x6E, "NumpadDecimal"),
    (0x6F, "NumpadDivide"),
    (0x71, "F2"),
    (0x72, "F3"),
    (0x73, "F4"),
    (0x74, "F5"),
    (0x75, "F6"),
    (0x76, "F7"),
    (0x77, "F8"),
    (0x78, "F9"),
    (0x79, "F10"),
    (0x7A, "F11"),
    (0x7B, "F12"),
    (0x90, "NumLock"),
    (0x91, "ScrollLock"),
    (LSHIFT, "LShift"),
    (0xA1, "RShift"),
    (LCTRL, "LCtrl"),
    (0xA3, "RCtrl"),
    (0xA4, "LAlt"),
    (0xA5, "RAlt"),
    (0xBA, "Semicolon"),
    (0xBB, "Equals"),
    (0xBC, "Comma"),
    (0xBD, "Minus"),
    (0xBE, "Period"),
    (0xBF, "Slash"),
    (0xC0, "Grave"),
    (0xDB, "LBracket"),
    (0xDC, "Backslash"),
    (0xDD, "RBracket"),
    (0xDE, "Apostrophe"),
    (0xE2, "Oem102"),
];

/// Other names the file may use.
const ALIASES: &[(&str, u8)] = &[
    ("LMB", 0x01),
    ("RMB", 0x02),
    ("MMB", 0x04),
    ("Back", BACKSPACE),
    ("Return", ENTER),
    ("Escape", ESC),
    ("Spacebar", SPACE),
    ("Control", 0x11),
    ("LControl", LCTRL),
    ("RControl", 0xA3),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("Ins", 0x2D),
    ("Del", 0x2E),
    ("Tilde", 0xC0),
    ("Backquote", 0xC0),
    ("Plus", 0xBB),
];

const ALNUM: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// The name of virtual key `vk`, if it is one we name.
pub fn key_name(vk: u8) -> Option<&'static str> {
    match vk {
        b'A'..=b'Z' => Some(&ALNUM[usize::from(vk - b'A')..][..1]),
        b'0'..=b'9' => Some(&ALNUM[26 + usize::from(vk - b'0')..][..1]),
        _ => NAMES.iter().find(|(k, _)| *k == vk).map(|(_, n)| *n),
    }
}

/// The virtual key named `name` (any case), if any. F1 is none: it is the
/// overlay's.
pub fn key_by_name(name: &str) -> Option<u8> {
    let name = name.trim();
    if let [c] = name.as_bytes()
        && c.is_ascii_alphanumeric()
    {
        return Some(c.to_ascii_uppercase());
    }
    NAMES
        .iter()
        .map(|&(vk, n)| (n, vk))
        .chain(ALIASES.iter().copied())
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, vk)| vk)
}

/// Whether `vk` can be bound: a key we name, not F1.
pub fn bindable(vk: u8) -> bool {
    vk != F1 && key_name(vk).is_some()
}

/// Whether `vk` is a mouse button.
pub fn is_mouse(vk: u8) -> bool {
    MOUSE_BUTTONS.contains(&vk)
}

/// The keys and mouse settings of the stand-in pad.
#[derive(Clone, Debug, PartialEq)]
pub struct Controls {
    /// The keys of each of [`BINDINGS`], in its order; none leaves it unbound.
    pub keys: Vec<Vec<u8>>,
    /// Mouse look speed, 1 as it was before there was a setting.
    pub mouse_sens: f32,
    pub invert_y: bool,
    /// Mouse look: a click in the game's window takes the cursor.
    pub mouse_look: bool,
}

impl Default for Controls {
    fn default() -> Self {
        Controls {
            keys: BINDINGS.iter().map(|b| b.defaults.to_vec()).collect(),
            mouse_sens: 1.0,
            invert_y: false,
            mouse_look: true,
        }
    }
}

/// Mouse look speeds the file and the launcher take.
pub const SENS_RANGE: (f32, f32) = (0.1, 5.0);

fn flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// `key=value` of a line, without a `#` comment; `None` for no setting.
fn setting(line: &str) -> Option<(&str, &str)> {
    let line = line.split('#').next().unwrap_or("");
    let (k, v) = line.split_once('=')?;
    Some((k.trim(), v.trim()))
}

impl Controls {
    /// The binding named `name` (any case).
    pub fn index(name: &str) -> Option<usize> {
        BINDINGS.iter().position(|b| b.name.eq_ignore_ascii_case(name.trim()))
    }

    /// From the file's text; what is wrong in it, each a line of its own,
    /// keeps the default.
    pub fn parse(text: &str) -> (Controls, Vec<String>) {
        let mut c = Controls::default();
        let mut warnings = Vec::new();
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for (n, line) in text.lines().enumerate() {
            let Some((key, value)) = setting(line) else {
                if !line.split('#').next().unwrap_or("").trim().is_empty() {
                    warnings.push(format!("line {}: no `name=value`: {}", n + 1, line.trim()));
                }
                continue;
            };
            match key.to_ascii_lowercase().as_str() {
                "mouse_sens" => match value.parse::<f32>() {
                    Ok(v) if v.is_finite() && v > 0.0 => c.mouse_sens = v.clamp(SENS_RANGE.0, SENS_RANGE.1),
                    _ => warnings.push(format!("line {}: mouse_sens `{value}` is no positive number", n + 1)),
                },
                "invert_y" => match flag(value) {
                    Some(v) => c.invert_y = v,
                    None => warnings.push(format!("line {}: invert_y `{value}` is not 0 or 1", n + 1)),
                },
                "mouse_look" => match flag(value) {
                    Some(v) => c.mouse_look = v,
                    None => warnings.push(format!("line {}: mouse_look `{value}` is not 0 or 1", n + 1)),
                },
                _ => match Controls::index(key) {
                    Some(i) => match keys(value) {
                        Ok(list) => {
                            if list.len() > MAX_KEYS {
                                warnings.push(format!("line {}: {key} has more than {MAX_KEYS} keys; the first {MAX_KEYS} are kept", n + 1));
                            }
                            c.keys[i] = list.into_iter().take(MAX_KEYS).collect();
                        }
                        Err(e) => warnings.push(format!("line {}: {key}: {e}; its default is kept", n + 1)),
                    },
                    None => warnings.push(format!("line {}: `{key}` is no setting of ours; left as it is", n + 1)),
                },
            }
        }
        (c, warnings)
    }

    /// `old` (the file as it is) with our settings in it: our lines changed
    /// in place, the missing ones added, every other line kept.
    pub fn write_into(&self, old: &str) -> String {
        let (bom, old) = old.strip_prefix('\u{feff}').map_or(("", old), |body| ("\u{feff}", body));
        let ours = self.lines();
        let mut written = vec![false; ours.len()];
        let mut out: Vec<String> = Vec::new();
        if old.trim().is_empty() {
            out.push("# ReVIctory keyboard and mouse controls (README: Controls). Up to 3 keys each, `,` between.".into());
        }
        for line in old.lines() {
            let mine = setting(line).and_then(|(k, _)| ours.iter().position(|(name, _)| name.eq_ignore_ascii_case(k)));
            match mine {
                // A second line of the same name is dropped.
                Some(i) if written[i] => {}
                Some(i) => {
                    written[i] = true;
                    out.push(format!("{}={}", ours[i].0, ours[i].1));
                }
                None => out.push(line.to_owned()),
            }
        }
        for (i, (name, value)) in ours.iter().enumerate() {
            if !written[i] {
                out.push(format!("{name}={value}"));
            }
        }
        format!("{bom}{}\n", out.join("\n"))
    }

    /// Our settings as `(name, value)`, in the file's order.
    fn lines(&self) -> Vec<(&'static str, String)> {
        let bit = |b: bool| if b { "1" } else { "0" }.to_owned();
        let mut all: Vec<(&'static str, String)> =
            BINDINGS.iter().enumerate().map(|(i, b)| (b.name, self.names(i).join(","))).collect();
        all.push(("mouse_sens", format!("{}", self.mouse_sens)));
        all.push(("invert_y", bit(self.invert_y)));
        all.push(("mouse_look", bit(self.mouse_look)));
        all
    }

    /// The names of binding `i`'s keys.
    pub fn names(&self, i: usize) -> Vec<&'static str> {
        self.keys.get(i).map_or(Vec::new(), |keys| keys.iter().filter_map(|&vk| key_name(vk)).collect())
    }

    /// Makes `vk` binding `i`'s first key; its other keys stay. A binding
    /// that had `vk` loses it: that one is returned.
    pub fn set_first(&mut self, i: usize, vk: u8) -> Option<usize> {
        let from = self.take(i, vk);
        let keys = &mut self.keys[i];
        keys.retain(|&k| k != vk);
        if keys.is_empty() {
            keys.push(vk);
        } else {
            keys[0] = vk;
        }
        from
    }

    /// Adds `vk` to binding `i` after its first key (dropping its last one
    /// when it has [`MAX_KEYS`] already). As [`Controls::set_first`].
    pub fn add_extra(&mut self, i: usize, vk: u8) -> Option<usize> {
        let from = self.take(i, vk);
        let keys = &mut self.keys[i];
        if keys.contains(&vk) {
            return from;
        }
        if keys.len() >= MAX_KEYS {
            keys.truncate(MAX_KEYS - 1);
        }
        let at = keys.len().min(1);
        keys.insert(at, vk);
        from
    }

    /// Drops every key of binding `i` but its first.
    pub fn clear_extra(&mut self, i: usize) {
        self.keys[i].truncate(1);
    }

    /// Binding `i` as it is by default; a binding that had one of those
    /// keys loses it.
    pub fn reset(&mut self, i: usize) {
        for &vk in BINDINGS[i].defaults {
            self.take(i, vk);
        }
        self.keys[i] = BINDINGS[i].defaults.to_vec();
    }

    /// Takes `vk` from every binding but `keep`; the first that had it.
    fn take(&mut self, keep: usize, vk: u8) -> Option<usize> {
        let mut from = None;
        for (i, keys) in self.keys.iter_mut().enumerate() {
            if i != keep && keys.contains(&vk) {
                keys.retain(|&k| k != vk);
                from = from.or(Some(i));
            }
        }
        from
    }
}

/// A binding's keys from `Name,Name`: an empty value is none; a name that is
/// no key an error.
fn keys(value: &str) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    for name in value.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if name.eq_ignore_ascii_case("F1") {
            return Err("F1 opens the overlay's menu and cannot be bound".into());
        }
        let vk = key_by_name(name).ok_or_else(|| format!("`{name}` is no key name"))?;
        if !out.contains(&vk) {
            out.push(vk);
        }
    }
    Ok(out)
}

/// Where the controls are kept: `VICTORY_CONTROLS`, else
/// `%LOCALAPPDATA%\revictory\controls.txt`.
pub fn path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("VICTORY_CONTROLS").filter(|p| !p.is_empty()) {
        return Some(p.into());
    }
    Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("revictory").join("controls.txt"))
}

/// The controls of this run: the file (defaults where it has none or is
/// not there), then `VICTORY_MOUSE_SENS` and `VICTORY_MOUSE_INVERT_Y` over
/// it.
#[cfg_attr(test, allow(dead_code))]
pub(super) fn load() -> Controls {
    let file = path();
    let text = file.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
    let (mut c, warnings) = Controls::parse(text.as_deref().unwrap_or(""));
    let shown = file.as_ref().map_or_else(String::new, |p| p.display().to_string());
    for w in &warnings {
        tracing::warn!(file = %shown, "controls: {w}");
    }
    if let Some(v) = std::env::var("VICTORY_MOUSE_SENS").ok().and_then(|s| s.trim().parse::<f32>().ok())
        && v.is_finite()
        && v > 0.0
    {
        c.mouse_sens = v.clamp(SENS_RANGE.0, SENS_RANGE.1);
    }
    if let Some(v) = std::env::var("VICTORY_MOUSE_INVERT_Y").ok().and_then(|s| flag(&s)) {
        c.invert_y = v;
    }
    if std::env::var_os("VICTORY_KBM_GTA").is_some() {
        tracing::info!("VICTORY_KBM_GTA is no longer needed: the keyboard and mouse always have the PC layout (controls.txt)");
    }
    tracing::info!(
        file = %shown,
        found = text.is_some(),
        mouse_look = c.mouse_look,
        mouse_sens = c.mouse_sens,
        invert_y = c.invert_y,
        "controls"
    );
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_on_first_binding_survives_edit_without_duplicate() {
        let old = "\u{feff}a=Mouse5\r\n# custom\r\n";
        let (mut c, warnings) = Controls::parse(old);
        assert!(warnings.is_empty());
        let index = Controls::index("a").unwrap();
        assert_eq!(c.names(index), ["Mouse5"]);
        c.keys[index].clear();
        let saved = c.write_into(old);
        assert!(saved.starts_with("\u{feff}a=\n# custom\n"));
        assert_eq!(saved.matches("a=").count(), 1);
        assert_eq!(Controls::parse(&saved), (c, Vec::new()));
    }

    #[test]
    fn every_name_is_read_back_as_its_key() {
        for vk in 0..=255u8 {
            if let Some(name) = key_name(vk) {
                assert_eq!(key_by_name(name), Some(vk), "{name}");
                assert_eq!(key_by_name(&name.to_ascii_lowercase()), Some(vk), "{name}");
            }
        }
        assert_eq!(key_by_name("w"), Some(b'W'));
        assert_eq!(key_by_name("7"), Some(b'7'));
        assert_eq!(key_by_name(" lctrl "), Some(0xA2));
        assert_eq!(key_by_name("Escape"), Some(0x1B));
        assert_eq!(key_by_name("F1"), None);
        assert_eq!(key_by_name("F12"), Some(0x7B));
        assert_eq!(key_by_name("Mouse5"), Some(0x06));
        assert_eq!(key_by_name("Nope"), None);
        assert!(!bindable(0x70) && bindable(0x71) && bindable(0x01) && !bindable(0x07));
        // Every default is a key with a name, and none is in two bindings.
        let mut seen = Vec::new();
        for b in &BINDINGS {
            assert!(!b.defaults.is_empty() && b.defaults.len() <= MAX_KEYS, "{}", b.name);
            for &vk in b.defaults {
                assert!(bindable(vk), "{}", b.name);
                assert!(!seen.contains(&vk), "{} twice", key_name(vk).unwrap());
                seen.push(vk);
            }
        }
        assert_eq!(BINDINGS[MENU_BINDING].name, "menu");
    }

    #[test]
    fn the_file_is_read_with_its_mistakes_left_out() {
        let text = "# my keys\n\
            a = Space\n\
            b=C, LCtrl ,  Backspace # crouch\n\
            x=\n\
            y=E,Nope\n\
            lb=F1\n\
            rb=Q,E,R,T\n\
            l3=shift\n\
            r3=MMB,v,V\n\
            jump=Space\n\
            this line is nothing\n\
            mouse_sens=2.5\n\
            invert_y=yes\n\
            mouse_look=0\n";
        let (c, warnings) = Controls::parse(text);
        let d = Controls::default();
        let at = |name: &str| c.keys[Controls::index(name).unwrap()].clone();
        assert_eq!(at("a"), [0x20]);
        assert_eq!(at("b"), [b'C', 0xA2, 0x08]);
        assert!(at("x").is_empty(), "an empty value unbinds");
        assert_eq!(at("y"), d.keys[3], "an unknown name keeps the default");
        assert_eq!(at("lb"), d.keys[4], "F1 keeps the default");
        assert_eq!(at("rb"), [b'Q', b'E', b'R'], "three at most");
        assert_eq!(at("l3"), [0x10]);
        assert_eq!(at("r3"), [0x04, b'V'], "the same key once");
        assert_eq!(at("view"), d.keys[10], "a binding not named keeps its default");
        assert_eq!((c.mouse_sens, c.invert_y, c.mouse_look), (2.5, true, false));
        assert_eq!(warnings.len(), 5, "{warnings:#?}");
        for (w, has) in warnings.iter().zip(["Nope", "F1", "more than", "jump", "no `name=value`"]) {
            assert!(w.contains(has), "{w}");
        }
        let (c, w) = Controls::parse("");
        assert_eq!((c, w.len()), (Controls::default(), 0));
        let (c, w) = Controls::parse("mouse_sens=-1\nmouse_sens=99\ninvert_y=maybe");
        assert_eq!((c.mouse_sens, c.invert_y, w.len()), (SENS_RANGE.1, false, 2));
    }

    #[test]
    fn what_is_written_is_read_back_and_other_lines_stay() {
        let mut c = Controls { mouse_sens: 1.75, invert_y: true, ..Controls::default() };
        let a = Controls::index("a").unwrap();
        let b = Controls::index("b").unwrap();
        let view = Controls::index("view").unwrap();
        // M taken from the map for jumping; the map is left with none.
        assert_eq!(c.set_first(a, b'M'), Some(view));
        assert_eq!(c.keys[a], [b'M', 0x0D]);
        assert!(c.keys[view].is_empty());
        assert_eq!(c.add_extra(b, 0xA3), None);
        assert_eq!(c.keys[b], [b'C', 0xA3, 0xA2]);
        c.clear_extra(b);
        assert_eq!(c.keys[b], [b'C']);
        let old = "# mine\nfuture_setting=7\na=Q\nb=X\nb=Y\n";
        let text = c.write_into(old);
        assert!(text.starts_with("# mine\nfuture_setting=7\na=M,Enter\nb=C\n"), "{text}");
        assert_eq!(text.matches("\nb=").count(), 1);
        let (back, warnings) = Controls::parse(&text);
        assert_eq!(warnings.len(), 1, "only the setting that is not ours: {warnings:?}");
        assert_eq!(back, c);
        // A new file has every setting.
        let (fresh, warnings) = Controls::parse(&Controls::default().write_into(""));
        assert_eq!((fresh, warnings.len()), (Controls::default(), 0));
        // One binding back to its default takes its keys back.
        c.reset(view);
        assert_eq!(c.keys[view], [b'M']);
        assert_eq!(c.keys[a], [0x0D]);
    }
}
