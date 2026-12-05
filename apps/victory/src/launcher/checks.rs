//! What is looked at before a start: whether the adapter that renders owns
//! the desktop's primary output (a run presenting across adapters froze
//! this PC once, 2026-12-02), the measurement scripts' marker files in the
//! coordination folder (`build-ok`, `stop`, `user-playing`, as
//! `D:\victory-runs\play-mission.ps1` keeps them), and the game processes
//! a measurement run has.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use victory_shader::emit::host::adapters::{self, Listing, Pick};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE, SYSTEMTIME};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// The processes of a game run (and of a measurement batch's), without
/// `.exe`: any of them running means a run is going.
pub(super) const GAME_PROCESSES: [&str; 7] =
    ["victory", "victory-diag", "victory-plain", "victory-hwrt", "victory-hwrt-diag", "game_scarlett_master", "jaxe"];

/// The display check's finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Display {
    /// The adapter that renders owns the desktop's primary output.
    Same { adapter: String },
    /// Another adapter owns it: the frames would be shown across adapters.
    Across { render: String, owner: String },
    /// The pinned adapter matches none.
    NoMatch { requested: String },
    /// No hardware adapter, or no output holds the desktop's 0,0.
    Nothing,
    /// DXGI could not list the adapters.
    Failed(String),
}

impl Display {
    pub(super) fn fine(&self) -> bool {
        matches!(self, Display::Same { .. })
    }

    /// Short, for the launcher's list of checks.
    pub(super) fn short(&self) -> String {
        match self {
            Display::Same { adapter } => format!("{} shows it", short_name(adapter)),
            Display::Across { owner, .. } => format!("desktop on {}", short_name(owner)),
            Display::NoMatch { requested } => format!("no adapter \"{requested}\""),
            Display::Nothing => "no primary output found".into(),
            Display::Failed(_) => "adapters not listed".into(),
        }
    }

    /// Why a start is refused, in plain words.
    pub(super) fn why(&self) -> String {
        match self {
            Display::Same { .. } => String::new(),
            Display::Across { render, owner } => format!(
                "The game would render on {render}, but the desktop's main screen belongs to {owner}. \
                 Its frames would go across the two adapters, and a run like that froze this PC once. \
                 Turn on the screen connected to {render} (or make it the main display), then start again."
            ),
            Display::NoMatch { requested } => format!(
                "The rendering adapter is set to \"{requested}\" (Advanced tab or extra settings), and no \
                 graphics adapter has that name: the game would render nothing."
            ),
            Display::Nothing => "No graphics adapter owns the desktop's main screen (or none was found), so \
                 the game would show its frames across adapters or not at all."
                .into(),
            Display::Failed(e) => format!("The graphics adapters could not be listed ({e}), so it is not known \
                 where the game's frames would be shown."),
        }
    }
}

/// `AMD Radeon RX 9070 XT` → `RX 9070 XT`.
fn short_name(name: &str) -> String {
    name.trim_start_matches("AMD ").trim_start_matches("Radeon ").trim_start_matches("NVIDIA ").trim_start_matches("GeForce ").to_owned()
}

/// Judges `listing` for a run pinned with `requested`
/// (`VICTORY_D3D12_ADAPTER`; empty: the layer's own pick).
pub(super) fn judge(listing: &Listing, requested: &str) -> Display {
    let pick = listing.pick(requested);
    let Some(render) = pick.index().and_then(|i| listing.get(i)) else {
        return if matches!(pick, Pick::NoMatch) {
            Display::NoMatch { requested: requested.trim().to_owned() }
        } else {
            Display::Nothing
        };
    };
    match adapters::primary_owner(&listing.adapters) {
        Some((owner, _)) if owner.index == render.index => Display::Same { adapter: render.name.clone() },
        Some((owner, _)) => Display::Across { render: render.name.clone(), owner: owner.name.clone() },
        None => Display::Nothing,
    }
}

/// The display check on this PC (only DXGI queries; no device is made).
pub(super) fn display(requested: &str) -> Display {
    match adapters::list() {
        Ok(listing) => judge(&listing, requested),
        Err(e) => Display::Failed(e.to_string()),
    }
}

/// The game processes running now (their names), this process left out
/// (the launcher is a `victory.exe` too).
pub(super) fn game_processes() -> Vec<String> {
    let mut out = Vec::new();
    let own = std::process::id();
    // SAFETY: a snapshot of ours, walked with a sized entry and closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return out;
        }
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap, &mut entry) != 0;
        while more {
            let n = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..n]);
            if entry.th32ProcessID != own && is_game_process(&name) {
                out.push(name);
            }
            more = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// Whether `name` (`victory.exe`) is one of [`GAME_PROCESSES`] exactly (a
/// loose match took `Elgato.WaveLink.exe` once).
pub(super) fn is_game_process(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    GAME_PROCESSES.contains(&stem)
}

/// The measurement scripts' marker files in one folder.
pub(super) struct Coordination {
    pub dir: PathBuf,
}

/// Held while the user plays: `user-playing` in the coordination folder,
/// removed when dropped (also when the start failed or was cancelled).
pub(super) struct Playing {
    path: PathBuf,
}

impl Drop for Playing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Ok(mut held) = HELD.lock()
            && held.as_deref() == Some(self.path.as_path())
        {
            *held = None;
        }
    }
}

/// The `user-playing` file held now, so that closing the launcher removes it.
static HELD: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Removes a `user-playing` file still held (the launcher is closing).
pub(super) fn let_go() {
    if let Ok(mut held) = HELD.lock()
        && let Some(path) = held.take()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// How waiting for a measurement run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Waited {
    /// Nothing was running.
    Free,
    /// A run was going and has ended.
    Ended,
    Cancelled,
}

impl Coordination {
    pub(super) fn new(dir: &str) -> Option<Coordination> {
        let dir = dir.trim().trim_matches('"');
        (!dir.is_empty()).then(|| Coordination { dir: PathBuf::from(dir) })
    }

    /// A build runs (`build-ok`: implementers keep it while compiling).
    pub(super) fn build_running(&self) -> bool {
        self.dir.join("build-ok").exists()
    }

    /// A measurement batch is going (`batch-running`).
    pub(super) fn batch_running(&self) -> bool {
        self.dir.join("batch-running").exists()
    }

    /// Tells a measurement batch to end after its current run (`stop`; the
    /// next batch removes it when it starts).
    pub(super) fn ask_stop(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::write(self.dir.join("stop"), b"")
    }

    /// Holds `user-playing` until the [`Playing`] is dropped.
    pub(super) fn hold_playing(&self) -> std::io::Result<Playing> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join("user-playing");
        std::fs::write(&path, b"")?;
        if let Ok(mut held) = HELD.lock() {
            *held = Some(path.clone());
        }
        Ok(Playing { path })
    }
}

/// Waits until `running` finds no run, looking every `every`, as long as
/// `cancelled` says go on; `waiting` is told each time a run was found.
/// After a run ended, `settle` more (the scripts' own pause).
pub(super) fn wait_for_runs(
    mut running: impl FnMut() -> Vec<String>,
    cancelled: impl Fn() -> bool,
    mut waiting: impl FnMut(&[String], Duration),
    every: Duration,
    settle: Duration,
) -> Waited {
    let since = Instant::now();
    let mut any = false;
    loop {
        if cancelled() {
            return Waited::Cancelled;
        }
        let now = running();
        if now.is_empty() {
            break;
        }
        any = true;
        waiting(&now, since.elapsed());
        std::thread::sleep(every);
    }
    if !any {
        return Waited::Free;
    }
    let end = Instant::now() + settle;
    while Instant::now() < end {
        if cancelled() {
            return Waited::Cancelled;
        }
        std::thread::sleep(every.min(Duration::from_millis(250)));
    }
    Waited::Ended
}

/// A time as the local clock shows it: year, month, day, hour, minute,
/// second.
pub(super) fn local(t: std::time::SystemTime) -> [u16; 6] {
    let ticks = t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() / 100) as u64 + 116_444_736_000_000_000;
    let file = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut here) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: plain conversions into our own structures.
    unsafe {
        FileTimeToSystemTime(&file, &mut utc);
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut here) == 0 {
            here = utc;
        }
    }
    [here.wYear, here.wMonth, here.wDay, here.wHour, here.wMinute, here.wSecond]
}

/// `2026-12-05 01:22`.
pub(super) fn date_text(t: std::time::SystemTime) -> String {
    let [y, mo, d, h, mi, _] = local(t);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
}

/// A runtime build the launcher can run: a `victory*.exe` next to it or
/// next to the game.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Build {
    pub path: PathBuf,
    pub date: String,
    /// This launcher itself.
    pub own: bool,
}

impl Build {
    /// How the selector shows it.
    pub(super) fn label(&self) -> String {
        let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if self.own {
            format!("This launcher ({name}, {})", self.date)
        } else {
            format!("{name}  \u{00b7}  {}  \u{00b7}  {}", self.date, self.path.parent().map(|p| p.display().to_string()).unwrap_or_default())
        }
    }
}

/// This executable first, then every other `victory*.exe` in `folders`,
/// newest first.
pub(super) fn builds(own: &Path, folders: &[&Path]) -> Vec<Build> {
    let date = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let same = |a: &Path, b: &Path| {
        a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    };
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for dir in folders {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for path in entries.filter_map(Result::ok).map(|e| e.path()) {
            let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if !(name.starts_with("victory") && name.ends_with(".exe")) || same(&path, own) {
                continue;
            }
            if found.iter().any(|(_, p)| same(p, &path)) {
                continue;
            }
            found.push((date(&path).unwrap_or(std::time::UNIX_EPOCH), path));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out = vec![Build { path: own.to_owned(), date: date(own).map(date_text).unwrap_or_default(), own: true }];
    out.extend(found.into_iter().map(|(t, path)| Build { path, date: date_text(t), own: false }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_shader::emit::host::adapters::{Adapter, Output};

    fn pc(desktop_on: u32) -> Listing {
        let display = Output { device_name: r"\\.\DISPLAY1".into(), desktop: [0, 0, 1920, 1080], attached: true };
        let adapter = |index: u32, name: &str, software: bool| Adapter {
            index,
            name: name.to_owned(),
            vendor_id: 0x1002,
            device_id: 0x7550,
            dedicated_mb: 16304,
            software,
            luid: (index, 0),
            outputs: if index == desktop_on { vec![display.clone()] } else { vec![] },
        };
        Listing {
            adapters: vec![
                adapter(0, "AMD Radeon(TM) Graphics", false),
                adapter(1, "AMD Radeon RX 9070 XT", false),
                adapter(2, "Microsoft Basic Render Driver", true),
            ],
            high_performance: vec![1, 0, 2],
        }
    }

    #[test]
    fn the_display_check_refuses_presenting_across_adapters() {
        assert_eq!(judge(&pc(1), "RX 9070"), Display::Same { adapter: "AMD Radeon RX 9070 XT".into() });
        assert!(judge(&pc(1), "").fine(), "unpinned: the high-performance one");
        let across = judge(&pc(0), "RX 9070");
        assert!(!across.fine());
        assert!(across.why().contains("AMD Radeon(TM) Graphics"), "{}", across.why());
        assert_eq!(judge(&pc(0), "Radeon(TM)"), Display::Same { adapter: "AMD Radeon(TM) Graphics".into() });
        assert_eq!(judge(&pc(1), "4090"), Display::NoMatch { requested: "4090".into() });
        assert_eq!(judge(&pc(9), ""), Display::Nothing);
    }

    #[test]
    fn the_marker_files_are_kept_as_the_scripts_keep_them() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("runs");
        let c = Coordination::new(&format!("\"{}\"", place.display())).unwrap();
        assert!(Coordination::new("  ").is_none());
        assert!(!c.build_running() && !c.batch_running());
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(place.join("build-ok"), b"").unwrap();
        assert!(c.build_running());
        c.ask_stop().unwrap();
        assert!(place.join("stop").is_file());
        {
            let _playing = c.hold_playing().unwrap();
            assert!(place.join("user-playing").is_file());
        }
        assert!(!place.join("user-playing").exists(), "gone with the guard");
        let _again = c.hold_playing().unwrap();
        let_go();
        assert!(!place.join("user-playing").exists(), "gone when the launcher closes");

        // Waiting: nothing running; a run that ends after two looks; cancelled.
        let quick = Duration::from_millis(1);
        assert_eq!(wait_for_runs(Vec::new, || false, |_, _| {}, quick, quick), Waited::Free);
        let mut left = 2;
        let mut seen = 0;
        let ended = wait_for_runs(
            || {
                left -= 1;
                if left >= 0 { vec!["victory-plain.exe".into()] } else { Vec::new() }
            },
            || false,
            |names, _| {
                seen += 1;
                assert_eq!(names, ["victory-plain.exe"]);
            },
            quick,
            quick,
        );
        assert_eq!((ended, seen), (Waited::Ended, 2));
        assert_eq!(wait_for_runs(|| vec!["jaxe.exe".into()], || true, |_, _| {}, quick, quick), Waited::Cancelled);
    }

    #[test]
    fn game_processes_are_matched_exactly() {
        for name in ["victory.exe", "VICTORY-PLAIN.EXE", "victory-hwrt-diag.exe", "game_scarlett_master.exe", "jaxe.exe"] {
            assert!(is_game_process(name), "{name}");
        }
        for name in ["Elgato.WaveLink.exe", "victory-up1.exe", "victory-hwrt-r14.exe", "notepad.exe"] {
            assert!(!is_game_process(name), "{name}");
        }
    }

    #[test]
    fn builds_are_listed_newest_first_after_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("victory.exe");
        for name in ["victory.exe", "victory-plain.exe", "notes.txt", "other.exe"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let all = builds(&own, &[dir.path(), dir.path()]);
        let names: Vec<String> = all.iter().map(|b| b.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["victory.exe", "victory-plain.exe"]);
        assert!(all[0].own && all[0].label().starts_with("This launcher (victory.exe, "));
        assert_eq!(local(std::time::UNIX_EPOCH + Duration::from_secs(86_400 * (365 + 196)))[..2], [1971, 7]);
    }
}
