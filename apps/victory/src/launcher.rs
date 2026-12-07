//! The launcher: what `victory.exe` shows when it is started without
//! arguments (from Explorer, next to the game). It chooses what a run gets
//! ([`choices`]), translates shaders and warms pipelines, and starts the game;
//! each of these is the chosen runtime build (this same executable unless
//! another `victory*.exe` is chosen) with the arguments `scripts/play.ps1`
//! gives it. Presets ([`presets`]) are whole test setups; `victory launcher
//! --preset <name> [--start | --print]` opens, starts or prints one.

mod checks;
mod choices;
mod presets;
mod window;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write as _};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::null;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use choices::Choices;
use victory_hle::modules::gameinput::controls::Controls;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
#[cfg(test)]
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetExitCodeProcess, INFINITE,
    PROCESS_INFORMATION, STARTUPINFOW, WaitForSingleObject,
};

const TITLE: &str = "game_scarlett_master.exe";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CANCELLED_CODE: u32 = 0xC000_013A;
/// A start the checks refused ([`Refusal`]).
const REFUSED_CODE: u32 = 0xE000_0001;
static BUSY: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);
static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
static ACTIVE_JOB: Mutex<Option<usize>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CacheCounts {
    shaders_fresh: bool,
    shaders_any: bool,
    shaders_count: usize,
    used_total: usize,
    used_missing: usize,
    known_total: usize,
    known_missing: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheHealth {
    Checking,
    /// The runtime build gave no answer (an older one without `warm --check`).
    Unknown,
    Cold,
    NeedsWork(CacheCounts),
    Warm(CacheCounts),
}

impl CacheHealth {
    fn from_counts(c: CacheCounts) -> Self {
        if !c.shaders_any && c.used_total == 0 && c.known_total == 0 {
            Self::Cold
        } else if !c.shaders_fresh || c.used_missing > 0 {
            Self::NeedsWork(c)
        } else {
            Self::Warm(c)
        }
    }

    fn needs_shaders(self) -> bool {
        match self {
            Self::Cold => true,
            Self::NeedsWork(c) => !c.shaders_fresh,
            Self::Checking | Self::Unknown | Self::Warm(_) => false,
        }
    }

    fn needs_warm(self) -> bool {
        match self {
            Self::NeedsWork(c) => c.used_missing > 0,
            Self::Checking | Self::Unknown | Self::Cold | Self::Warm(_) => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Progress {
    step: usize,
    steps: usize,
    title: String,
    done: usize,
    total: usize,
    detail: String,
}

fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let left = s.len() - i;
        if i > 0 && left.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_elapsed(secs: u64) -> String {
    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn parse_cache_status(line: &str) -> Option<CacheHealth> {
    let rest = line.strip_prefix("CACHE_STATUS ")?;
    let mut c = CacheCounts::default();
    for pair in rest.split_whitespace() {
        let Some((k, v)) = pair.split_once('=') else { continue };
        match k {
            "shaders_fresh" => c.shaders_fresh = v == "1",
            "shaders_any" => c.shaders_any = v == "1",
            "shaders_count" => c.shaders_count = v.parse().unwrap_or(0),
            "used_total" => c.used_total = v.parse().unwrap_or(0),
            "used_missing" => c.used_missing = v.parse().unwrap_or(0),
            "known_total" => c.known_total = v.parse().unwrap_or(0),
            "known_missing" => c.known_missing = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    Some(CacheHealth::from_counts(c))
}

fn parse_progress(line: &str, job: Job, step: usize, steps: usize) -> Option<Progress> {
    let parts: Vec<&str> = line.strip_prefix("PROGRESS ")?.split_whitespace().collect();
    match parts.as_slice() {
        ["shaders", files_done, files_total, shaders_done, elapsed] => {
            let files_done: usize = files_done.parse().ok()?;
            let files_total: usize = files_total.parse().ok()?;
            let shaders_done: usize = shaders_done.parse().ok()?;
            let elapsed: u64 = elapsed.parse().ok()?;
            let detail = if files_total == 0 {
                "Scanning game files...".to_owned()
            } else {
                format!(
                    "{} shaders cached  \u{00b7}  {} / {} files  \u{00b7}  {}",
                    fmt_num(shaders_done),
                    fmt_num(files_done),
                    fmt_num(files_total),
                    fmt_elapsed(elapsed)
                )
            };
            Some(Progress {
                step,
                steps,
                title: job.name().to_owned(),
                done: files_done,
                total: files_total,
                detail,
            })
        }
        ["warm", done, total, cached, compiled, elapsed] => {
            let done: usize = done.parse().ok()?;
            let total: usize = total.parse().ok()?;
            let cached: usize = cached.parse().ok()?;
            let compiled: usize = compiled.parse().ok()?;
            let elapsed: u64 = elapsed.parse().ok()?;
            let detail = if total == 0 {
                "All pipelines already up to date".to_owned()
            } else {
                format!(
                    "{} / {}  \u{00b7}  {} cached, {} compiled  \u{00b7}  {}",
                    fmt_num(done),
                    fmt_num(total),
                    fmt_num(cached),
                    fmt_num(compiled),
                    fmt_elapsed(elapsed)
                )
            };
            Some(Progress {
                step,
                steps,
                title: job.name().to_owned(),
                done,
                total,
                detail,
            })
        }
        _ => None,
    }
}

/// Terminates the active headless build/warm job tree (if any).
fn cancel() {
    CANCELLED.store(true, Ordering::Release);
    if let Ok(guard) = ACTIVE_JOB.lock()
        && let Some(raw) = *guard
    {
        // SAFETY: valid Job Object handle owned while the child runs.
        unsafe { TerminateJobObject(raw as HANDLE, CANCELLED_CODE) };
    }
}

/// Checks shader & pipeline cache freshness asynchronously for `c`'s settings.
fn probe_cache(window: HWND, c: Choices) {
    let seq = PROBE_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    let target = window as usize;
    std::thread::spawn(move || {
        let health = probe_cache_sync(&c).unwrap_or(CacheHealth::Unknown);
        if PROBE_SEQ.load(Ordering::Acquire) == seq {
            window::cache_updated(target as HWND, health);
        }
    });
}

fn probe_cache_sync(c: &Choices) -> Result<CacheHealth> {
    let here = here();
    let dir = Path::new(&c.exe).parent().filter(|p| p.is_dir()).unwrap_or(&here);
    let home = home()?;
    let env = job_env(Job::Warm, c, dir, &home, &here, checks::local(std::time::SystemTime::now()), true)?;
    let exe = runtime(c)?;
    let mut cmd = Command::new(&exe);
    cmd.args(["warm", "--check"]);
    cmd.env_clear();
    for (k, v) in env.values() {
        cmd.env(k, v);
    }
    if !here.as_os_str().is_empty() {
        cmd.current_dir(&here);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let output = cmd.output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(parse_cache_status)
        .context("no CACHE_STATUS line")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Job {
    Shaders,
    Warm,
    WarmAll,
    Play,
}

impl Job {
    fn name(self) -> &'static str {
        match self {
            Job::Shaders => "Translating shaders",
            Job::Warm => "Warming the pipelines you have used",
            Job::WarmAll => "Warming every known pipeline",
            Job::Play => "The game",
        }
    }

    fn arguments(self) -> &'static [&'static str] {
        match self {
            Job::Shaders => &["shaders"],
            Job::Warm => &["warm", "--used"],
            Job::WarmAll => &["warm"],
            Job::Play => &["run"],
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The folder settings and logs are kept in.
fn home() -> Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA")?;
    Ok(PathBuf::from(local).join("revictory"))
}

/// The folder this executable is in.
fn here() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

fn read(name: &str) -> String {
    home().ok().and_then(|h| std::fs::read_to_string(h.join(name)).ok()).unwrap_or_default()
}

/// AMD's DLLs (MIT licence, as in `bin/fidelityfx-2.4.0`), so that the
/// executable alone is enough.
const FIDELITYFX: [(&str, &[u8]); 4] = [
    ("LICENSE.txt", include_bytes!("../../../bin/fidelityfx-2.4.0/LICENSE.txt")),
    (
        "amd_fidelityfx_loader_dx12.dll",
        include_bytes!("../../../bin/fidelityfx-2.4.0/amd_fidelityfx_loader_dx12.dll"),
    ),
    (
        "amd_fidelityfx_upscaler_dx12.dll",
        include_bytes!("../../../bin/fidelityfx-2.4.0/amd_fidelityfx_upscaler_dx12.dll"),
    ),
    (
        "amd_fidelityfx_framegeneration_dx12.dll",
        include_bytes!("../../../bin/fidelityfx-2.4.0/amd_fidelityfx_framegeneration_dx12.dll"),
    ),
];

/// The folder of AMD's DLLs: one named in the environment, a `fidelityfx`
/// folder next to us, or our own copies, written out where they are not yet
/// (unless only `looking`).
fn fidelityfx(home: &Path, looking: bool) -> Result<PathBuf> {
    if let Some(named) = std::env::var_os("VICTORY_FIDELITYFX_DIR").filter(|v| !v.is_empty()) {
        return Ok(named.into());
    }
    let beside = here().join("fidelityfx");
    if beside.join(FIDELITYFX[2].0).is_file() {
        return Ok(beside);
    }
    let own = home.join("fidelityfx-2.4.0");
    if looking {
        return Ok(own);
    }
    std::fs::create_dir_all(&own)?;
    for (name, bytes) in FIDELITYFX {
        let path = own.join(name);
        if std::fs::read(&path).is_ok_and(|there| there == bytes) {
            continue;
        }
        let fresh = own.join(format!("{name}.new"));
        std::fs::write(&fresh, bytes).with_context(|| format!("writing {}", fresh.display()))?;
        std::fs::rename(&fresh, &path).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(own)
}

/// Whether a `victory.toml` in `dir` names the FidelityFX folder (it is left
/// to it then).
fn toml_names_fidelityfx(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("victory.toml"))
        .is_ok_and(|text| text.lines().any(|l| l.trim_start().starts_with("fidelityfx_dir")))
}

/// The runtime build that runs `c`: the one chosen, else this executable.
/// A path that is not absolute is taken from this executable's folder.
fn runtime(c: &Choices) -> Result<PathBuf> {
    let own = std::env::current_exe()?;
    let named = c.victory.trim().trim_matches('"');
    if named.is_empty() {
        return Ok(own);
    }
    let path = PathBuf::from(named);
    Ok(if path.is_absolute() { path } else { here().join(path) })
}

/// Whether `runtime` is a diagnostics build (it gets DRED, as play.ps1's
/// `-Build diag`): this executable as it was built, another by its name.
fn diagnostics(runtime: &Path) -> bool {
    if std::env::current_exe().is_ok_and(|own| own == runtime) {
        return cfg!(feature = "diagnostics");
    }
    runtime.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().contains("diag"))
}

/// The run's log, named as play.ps1 names its own
/// (`play-20261205-022801-fast-softpages.log`).
fn log_path(home: &Path, c: &Choices, stamp: [u16; 6]) -> PathBuf {
    let [y, mo, d, h, mi, s] = stamp;
    let mut name = format!("play-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}");
    for (on, part) in [(c.fast, "-fast"), (c.soft, "-softpages"), (c.rt == 2, "-hwrt")] {
        if on {
            name.push_str(part);
        }
    }
    home.join("logs").join(name + ".log")
}

/// Where a run's inputs are recorded: `drive-1205-022801.txt` in the
/// recordings folder.
fn record_path(home: &Path, c: &Choices, stamp: [u16; 6]) -> PathBuf {
    let [_, mo, d, h, mi, s] = stamp;
    let dir = c.rec_dir.trim().trim_matches('"');
    let dir = if dir.is_empty() { home.join("rec") } else { PathBuf::from(dir) };
    dir.join(format!("drive-{mo:02}{d:02}-{h:02}{mi:02}{s:02}.txt"))
}

/// Environment for a child job: inherits non-`VICTORY_*` variables plus path
/// variables, then applies the chosen launch settings. `stamp` (the local
/// time of the start) names the log and the recording; `write` lets it write
/// AMD's DLLs out and make the recordings folder (not for `--print`).
fn job_env(
    job: Job,
    c: &Choices,
    dir: &Path,
    home: &Path,
    here: &Path,
    stamp: [u16; 6],
    write: bool,
) -> Result<BTreeMap<String, (String, String)>> {
    const PATHS: [&str; 4] = ["VICTORY_CONFIG", "VICTORY_CACHE_DIR", "VICTORY_DATA_DIR", "VICTORY_FIDELITYFX_DIR"];
    let mut env = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let name = k.to_string_lossy().into_owned();
        let upper = name.to_uppercase();
        if upper.starts_with("VICTORY_") && !PATHS.contains(&upper.as_str()) {
            continue;
        }
        env.insert(upper, (name, v.to_string_lossy().into_owned()));
    }
    let mut put = |k: &str, v: String| {
        env.insert(k.to_uppercase(), (k.to_owned(), v));
    };
    put("VICTORY_GAME_DIR", dir.to_string_lossy().into_owned());
    for (k, v) in c.settings(diagnostics(&runtime(c)?)) {
        put(&k, v);
    }
    if !toml_names_fidelityfx(here) {
        put("VICTORY_FIDELITYFX_DIR", fidelityfx(home, !write)?.to_string_lossy().into_owned());
    }
    if c.log && job == Job::Play {
        put("VICTORY_LOG_FILE", log_path(home, c, stamp).to_string_lossy().into_owned());
    }
    if c.record && job == Job::Play {
        let file = record_path(home, c, stamp);
        if write && let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
        }
        put("VICTORY_INPUT_RECORD", file.to_string_lossy().into_owned());
    }
    Ok(env)
}

/// Quotes one Windows command-line argument per `CommandLineToArgvW` rules.
#[cfg(test)]
fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"')) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => slashes += 1,
            '"' => {
                for _ in 0..(slashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                slashes = 0;
            }
            _ => {
                for _ in 0..slashes {
                    out.push('\\');
                }
                slashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(slashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Builds a sorted UTF-16 `KEY=VALUE\0...\0\0` block for `CreateProcessW`
/// with `CREATE_UNICODE_ENVIRONMENT`.
#[cfg(test)]
fn env_block(env: &BTreeMap<String, (String, String)>) -> Vec<u16> {
    let mut out = Vec::new();
    for (k, v) in env.values() {
        out.extend(k.encode_utf16());
        out.push(b'=' as u16);
        out.extend(v.encode_utf16());
        out.push(0);
    }
    if out.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

/// Spawns `exe` with `args` in a brand-new visible console window without
/// inheriting the parent's (possibly detached or ConPTY) standard handles,
/// which avoids `ERROR_NOT_SUPPORTED (os error 50)` from `CreateProcessW`.
#[cfg(test)]
fn run_in_new_console(
    exe: &Path,
    args: &[&str],
    env: &BTreeMap<String, (String, String)>,
    cwd: &Path,
) -> std::io::Result<u32> {
    let exe_str = exe.to_string_lossy();
    let app = wide(&exe_str);
    let mut cmdline_str = quote_arg(&exe_str);
    for arg in args {
        cmdline_str.push(' ');
        cmdline_str.push_str(&quote_arg(arg));
    }
    let mut cmdline = wide(&cmdline_str);
    let mut env_buf = env_block(env);
    let cwd_buf = (!cwd.as_os_str().is_empty()).then(|| wide(&cwd.to_string_lossy()));
    let cwd_ptr = cwd_buf.as_ref().map_or(null(), |v| v.as_ptr());

    let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: valid NUL-terminated UTF-16 buffers, `bInheritHandles = 0`, and
    // `dwFlags = 0` so Windows gives the child fresh console stdio handles.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            cmdline.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NEW_CONSOLE | CREATE_UNICODE_ENVIRONMENT,
            env_buf.as_mut_ptr().cast(),
            cwd_ptr,
            &startup,
            &mut info,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: valid process and thread handles returned by `CreateProcessW`.
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = u32::MAX;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hThread);
        CloseHandle(info.hProcess);
        Ok(code)
    }
}

/// The runtime build, to do `Job::Play` with what is chosen.
fn play_command(c: &Choices, game: &Path, env: &BTreeMap<String, (String, String)>, here: &Path) -> Result<Command> {
    let mut cmd = Command::new(runtime(c)?);
    cmd.args(play_arguments(c, game));
    cmd.env_clear();
    for (k, v) in env.values() {
        cmd.env(k, v);
    }
    if !here.as_os_str().is_empty() {
        cmd.current_dir(here);
    }
    Ok(cmd)
}

/// The runtime build's arguments for a run of the game at `game`.
fn play_arguments(c: &Choices, game: &Path) -> Vec<String> {
    let mut out: Vec<String> = Job::Play.arguments().iter().map(|a| (*a).to_owned()).collect();
    out.push(game.to_string_lossy().into_owned());
    out.push("--execute".into());
    if c.series_s {
        out.extend(["--console".into(), "series-s".into()]);
    }
    out
}

/// What is done before the run for `c` (with the runtime build and the
/// run's settings).
fn preparation(c: &Choices) -> Vec<Job> {
    match c.prepare {
        1 => vec![Job::Warm],
        2 => vec![Job::Shaders, Job::Warm],
        _ => Vec::new(),
    }
}

/// Guard that binds a spawned child to a kill-on-close Job Object and exposes
/// it in [`ACTIVE_JOB`] so [`cancel`] kills the entire process tree.
struct JobGuard(HANDLE);

impl JobGuard {
    fn attach(process: HANDLE) -> Option<Self> {
        // SAFETY: standard Win32 Job Object creation and assignment.
        unsafe {
            let h = CreateJobObjectW(null(), null());
            if h.is_null() {
                return None;
            }
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let _ = AssignProcessToJobObject(h, process);
            if let Ok(mut slot) = ACTIVE_JOB.lock() {
                *slot = Some(h as usize);
            }
            Some(Self(h))
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = ACTIVE_JOB.lock()
            && *slot == Some(self.0 as usize)
        {
            *slot = None;
        }
        // SAFETY: owned handle returned by `CreateJobObjectW`.
        unsafe { CloseHandle(self.0) };
    }
}

/// Runs a headless shader-translation or pipeline-warming child process with
/// piped output, streaming live `PROGRESS` lines into the launcher UI while
/// mirroring normal output into `launcher-output.txt`.
fn run_with_progress(
    job: Job,
    step: usize,
    steps: usize,
    exe: &Path,
    env: &BTreeMap<String, (String, String)>,
    here: &Path,
    log_path: &Path,
    append_log: bool,
    window: HWND,
) -> Result<u32> {
    let mut cmd = Command::new(exe);
    cmd.args(job.arguments()).arg("--progress");
    cmd.env_clear();
    for (k, v) in env.values() {
        cmd.env(k, v);
    }
    if !here.as_os_str().is_empty() {
        cmd.current_dir(here);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().with_context(|| format!("{} could not be started", job.name()))?;
    let _job_guard = JobGuard::attach(child.as_raw_handle() as HANDLE);
    if CANCELLED.load(Ordering::Acquire) {
        cancel();
    }

    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append_log)
        .truncate(!append_log)
        .open(log_path)?;
    let log = std::sync::Arc::new(Mutex::new(log_file));
    if let Ok(mut f) = log.lock() {
        let _ = writeln!(f, "=== {} ===", job.name());
    }

    // Drain stderr on a helper thread so the pipe can never deadlock.
    let stderr_handle = child.stderr.take().map(|err| {
        let log = std::sync::Arc::clone(&log);
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if let Ok(mut f) = log.lock() {
                    let _ = writeln!(f, "{line}");
                }
            }
        })
    });

    window::progress(
        window,
        Some(Progress {
            step,
            steps,
            title: job.name().to_owned(),
            done: 0,
            total: 0,
            detail: "Starting...".to_owned(),
        }),
    );

    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(p) = parse_progress(&line, job, step, steps) {
                window::progress(window, Some(p));
            } else if let Ok(mut f) = log.lock() {
                let _ = writeln!(f, "{line}");
            }
        }
    }
    if let Some(h) = stderr_handle {
        let _ = h.join();
    }
    let code = child.wait()?.code().unwrap_or(-1) as u32;
    Ok(if CANCELLED.load(Ordering::Acquire) { CANCELLED_CODE } else { code })
}

/// Why a start was refused, for the window: in words, and whether it was
/// the display check (which "start anyway" may pass over).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub display: bool,
    pub text: String,
}

/// How the last run went.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LastRun {
    pub secs: u64,
    pub code: u32,
    pub log: Option<PathBuf>,
    /// Of the log's `NN.N fps,` lines.
    pub median_fps: Option<f64>,
}

/// The median of the `NN.N fps,` frame lines of a log.
fn median_fps(text: &str) -> Option<f64> {
    let mut all: Vec<f64> = text
        .lines()
        .filter_map(|l| {
            let at = l.find(" fps, ")?;
            let number = l[..at].rsplit(' ').next()?;
            number.contains('.').then(|| number.parse::<f64>().ok()).flatten()
        })
        .collect();
    if all.is_empty() {
        return None;
    }
    all.sort_by(f64::total_cmp);
    let n = all.len();
    Some(if n % 2 == 1 { all[n / 2] } else { (all[n / 2 - 1] + all[n / 2]) / 2.0 })
}

/// The adapter a run of `c` is pinned to (`VICTORY_D3D12_ADAPTER`, from
/// the choice or the extra settings), empty for the layer's pick.
fn requested_adapter(c: &Choices) -> String {
    c.settings(false).get("VICTORY_D3D12_ADAPTER").map(|v| v.trim().to_owned()).unwrap_or_default()
}

/// Does `jobs` one after the other, up to the first that fails. With the
/// game among them: the display check (unless `anyway`), and with a
/// coordination folder its marker files, first.
fn start(window: HWND, jobs: Vec<Job>, c: Choices, anyway: bool) {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    CANCELLED.store(false, Ordering::Release);
    let target = window as usize;
    std::thread::spawn(move || {
        let window = target as HWND;
        let (code, last) = work(window, &jobs, &c, anyway);
        window::progress(window, None);
        BUSY.store(false, Ordering::Release);
        window::done(window, code, last);
    });
}

fn work(window: HWND, jobs: &[Job], c: &Choices, anyway: bool) -> (u32, Job) {
    let refuse = |display: bool, text: String| {
        window::refused(window, Refusal { display, text });
        (REFUSED_CODE, Job::Play)
    };
    let plays = jobs.contains(&Job::Play);
    match runtime(c) {
        Ok(exe) if exe.is_file() => {}
        Ok(exe) => return refuse(false, format!("The runtime build {} was not found (Advanced tab).", exe.display())),
        Err(e) => return refuse(false, format!("{e:#}")),
    }
    let display_refused = || {
        if !plays || anyway || !c.display_check {
            return None;
        }
        let d = checks::display(&requested_adapter(c));
        (!d.fine()).then(|| d.why())
    };
    if let Some(why) = display_refused() {
        return refuse(true, why);
    }
    // The measurement scripts' markers: no start while a build runs; a
    // batch is told to stop and its run waited for; `user-playing` held
    // until the game has ended (dropped with `_playing`).
    let mut _playing = None;
    if plays && let Some(co) = checks::Coordination::new(&c.coordination_dir) {
        let building = || {
            format!(
                "A build is running right now ({} exists). Try again in a few minutes.",
                co.dir.join("build-ok").display()
            )
        };
        if co.build_running() {
            return refuse(false, building());
        }
        if let Err(e) = co.ask_stop() {
            return refuse(false, format!("{} could not be made: {e}", co.dir.join("stop").display()));
        }
        let waited = checks::wait_for_runs(
            checks::game_processes,
            || CANCELLED.load(Ordering::Acquire),
            |names, t| {
                window::progress(
                    window,
                    Some(Progress {
                        step: 0,
                        steps: 0,
                        title: "Waiting for a measurement run to end".into(),
                        done: 0,
                        total: 0,
                        detail: format!(
                            "{} running for {}  \u{00b7}  it was told to stop after this run (at most about 8 minutes); the game starts by itself then",
                            names.join(", "),
                            fmt_elapsed(t.as_secs())
                        ),
                    }),
                );
            },
            Duration::from_secs(2),
            Duration::from_secs(5),
        );
        window::progress(window, None);
        if waited == checks::Waited::Cancelled {
            return (CANCELLED_CODE, Job::Play);
        }
        if co.build_running() {
            return refuse(false, building());
        }
        match co.hold_playing() {
            Ok(p) => _playing = Some(p),
            Err(e) => return refuse(false, format!("{} could not be made: {e}", co.dir.join("user-playing").display())),
        }
    }
    let stamp = checks::local(std::time::SystemTime::now());
    let prep_steps = jobs.iter().filter(|j| **j != Job::Play).count();
    let (mut code, mut last) = (0u32, Job::Play);
    let mut prep_idx = 0usize;
    for &job in jobs {
        if CANCELLED.load(Ordering::Acquire) {
            code = CANCELLED_CODE;
            break;
        }
        last = job;
        if job != Job::Play {
            prep_idx += 1;
        } else {
            window::progress(window, None);
            // (Again after preparing: minutes may have gone by.)
            if prep_steps > 0
                && let Some(why) = display_refused()
            {
                return refuse(true, why);
            }
        }
        window::status(window, &format!("{} ...", job.name()));
        let began = Instant::now();
        let result = one(job, prep_idx, prep_steps, c, window, stamp);
        if job == Job::Play {
            let log = home().ok().filter(|_| c.log).map(|h| log_path(&h, c, stamp));
            let median_fps = log.as_deref().and_then(|l| std::fs::read_to_string(l).ok()).and_then(|t| median_fps(&t));
            let code = *result.as_ref().unwrap_or(&u32::MAX);
            window::last_run(window, LastRun { secs: began.elapsed().as_secs(), code, log, median_fps });
        }
        match result {
            Ok(0) => {}
            Ok(failed) => {
                code = failed;
                break;
            }
            Err(e) => {
                code = u32::MAX;
                window::say(window, &format!("{e:#}"));
                break;
            }
        }
    }
    (code, last)
}

fn one(job: Job, step: usize, steps: usize, c: &Choices, window: HWND, stamp: [u16; 6]) -> Result<u32> {
    let game = Path::new(&c.exe);
    let dir = game.parent().filter(|p| p.is_dir()).context("The game's executable was not found.")?;
    let home = home()?;
    std::fs::create_dir_all(home.join("logs"))?;
    let here = here();
    let env = job_env(job, c, dir, &home, &here, stamp, true)?;
    let log_path = home.join("logs").join("launcher-output.txt");
    if job == Job::Play {
        let mut cmd = play_command(c, game, &env, &here)?;
        let out = std::fs::File::create(&log_path)?;
        cmd.stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out).creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn().with_context(|| format!("{} could not be started", job.name()))?;
        window::hide(window);
        Ok(child.wait()?.code().unwrap_or(-1) as u32)
    } else {
        let exe = runtime(c)?;
        run_with_progress(job, step, steps, &exe, &env, &here, &log_path, step > 1, window)
    }
}

/// What a start of `c` runs, as `victory launcher --print` shows it: the
/// runtime build, what is done before, its arguments, and every `VICTORY_`
/// setting the game gets, sorted (to compare with a measured run's).
fn describe_run(c: &Choices, preset: Option<&presets::Preset>) -> Result<String> {
    use std::fmt::Write as _;
    let home = home()?;
    let here = here();
    let exe = runtime(c)?;
    let game = Path::new(&c.exe);
    let dir = game.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(&here);
    let env = job_env(Job::Play, c, dir, &home, &here, checks::local(std::time::SystemTime::now()), false)?;
    let mut out = String::new();
    if let Some(p) = preset {
        let _ = writeln!(out, "preset: {} ({})", p.name, p.path.display());
    }
    let _ = writeln!(out, "runtime: {}{}", exe.display(), if exe.is_file() { "" } else { "  (NOT FOUND)" });
    for job in preparation(c) {
        let _ = writeln!(
            out,
            "before: {} --progress  (the same settings, without VICTORY_LOG_FILE and VICTORY_INPUT_RECORD)",
            job.arguments().join(" ")
        );
    }
    let quoted: Vec<String> =
        play_arguments(c, game).iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() }).collect();
    let _ = writeln!(out, "arguments: {}", quoted.join(" "));
    let _ = writeln!(out, "working folder: {}", here.display());
    for (key, (name, value)) in &env {
        if key.starts_with("VICTORY_") {
            let _ = writeln!(out, "{name}={value}");
        }
    }
    Ok(out)
}

/// Keeps the user's own choices (and the preset chosen last, which is not
/// one of them). (What the game's menu saved meanwhile is read again when
/// a run is over, before the window can be used.)
fn keep(own: &Choices, preset: Option<&Path>) -> Result<()> {
    let home = home()?;
    std::fs::create_dir_all(&home)?;
    let mut text = own.own();
    if let Some(p) = preset {
        text.push_str(&format!("preset={}\n", p.display()));
    }
    std::fs::write(home.join("launcher.txt"), text)?;
    std::fs::write(home.join("overlay.txt"), own.menu(&read("overlay.txt")))?;
    Ok(())
}

/// The preset chosen when the launcher was last closed or started.
fn kept_preset() -> Option<presets::Preset> {
    let path = choices::lines(&read("launcher.txt")).get("preset").cloned().filter(|p| !p.is_empty())?;
    let text = std::fs::read_to_string(&path).ok()?;
    Some(presets::parse(&text, Path::new(&path)))
}

/// The presets folder (`%LOCALAPPDATA%\revictory\presets`).
fn preset_folder() -> Result<PathBuf> {
    Ok(presets::folder(&home()?))
}

/// What a preset runs: its choices, the game where the user's is unless it
/// names one.
fn with_game(p: &presets::Preset, own: &Choices) -> Choices {
    let mut c = p.choices.clone();
    if c.exe.trim().is_empty() {
        c.exe = own.exe.clone();
    }
    c
}

/// The keyboard and mouse controls, in the file the game reads when it
/// starts (`%LOCALAPPDATA%\revictory\controls.txt`; a script run's
/// `VICTORY_CONTROLS` is not the launcher's).
fn kept_controls() -> Controls {
    home().map(|h| choices::read_controls(&h.join("controls.txt"))).unwrap_or_default()
}

/// Keeps the controls (other lines of the file stay).
fn keep_controls(c: &Controls) -> Result<()> {
    let home = home()?;
    std::fs::create_dir_all(&home)?;
    choices::write_controls(&home.join("controls.txt"), c)?;
    Ok(())
}

/// What was kept; the game next to us where none was chosen or it is gone.
fn kept() -> Choices {
    let mut c = Choices::read(&read("launcher.txt"), &read("overlay.txt"));
    resolve_game(&mut c, &here());
    c
}

fn resolve_game(c: &mut Choices, launcher_dir: &Path) {
    let saved = Path::new(&c.exe);
    if saved.is_absolute() && saved.is_file() {
        return;
    }
    // A relative selection belongs to the startup directory, even when the child runs elsewhere.
    if saved.is_relative()
        && let Ok(path) = std::path::absolute(saved)
        && path.is_file()
    {
        c.exe = path.to_string_lossy().into_owned();
        return;
    }
    let beside = launcher_dir.join(TITLE);
    if beside.is_file() {
        c.exe = beside.to_string_lossy().into_owned();
    } else {
        c.exe.clear();
    }
}

/// Shows the launcher until it is closed.
pub(crate) fn run() -> Result<()> {
    window::run(window::Open::default())
}

/// `victory launcher`: the window with a preset chosen, started at once
/// with `start`; with `print`, what it would run, and nothing else.
pub(crate) fn command(preset: Option<String>, start: bool, print: bool) -> Result<()> {
    let preset = preset.map(|p| presets::find(&preset_folder()?, &p)).transpose()?;
    if let Some(p) = &preset {
        for key in &p.unknown {
            eprintln!("note: {} names \"{key}\", which the launcher does not know; it is left out", p.path.display());
        }
    }
    if print {
        let own = kept();
        let c = preset.as_ref().map_or_else(|| own.clone(), |p| with_game(p, &own));
        print!("{}", describe_run(&c, preset.as_ref())?);
        return Ok(());
    }
    window::run(window::Open { preset, start })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_game_takes_priority_over_portable_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let selected = dir.path().join("chosen.exe");
        let beside = dir.path().join(TITLE);
        std::fs::write(&selected, []).unwrap();
        std::fs::write(&beside, []).unwrap();
        let mut c = Choices { exe: selected.to_string_lossy().into_owned(), ..Choices::default() };
        resolve_game(&mut c, dir.path());
        assert_eq!(Path::new(&c.exe), selected);
        std::fs::remove_file(selected).unwrap();
        resolve_game(&mut c, dir.path());
        assert_eq!(Path::new(&c.exe), beside);
        std::fs::remove_file(beside).unwrap();
        resolve_game(&mut c, dir.path());
        assert!(c.exe.is_empty());
    }

    #[test]
    fn saved_game_relative_paths_use_startup_directory() {
        let startup = std::env::current_dir().unwrap();
        let launcher = tempfile::tempdir().unwrap();
        std::fs::write(launcher.path().join(TITLE), []).unwrap();

        // Unique fixtures in the real startup directory avoid changing the process-wide cwd.
        let bare = tempfile::Builder::new()
            .suffix(".exe")
            .tempfile_in(&startup)
            .unwrap();
        let subdir = tempfile::tempdir_in(&startup).unwrap();
        let nested = subdir.path().join(TITLE);
        std::fs::write(&nested, []).unwrap();
        for selected in [bare.path(), nested.as_path()] {
            let relative = selected.strip_prefix(&startup).unwrap();
            let mut c = Choices {
                exe: relative.to_string_lossy().into_owned(),
                ..Choices::default()
            };
            resolve_game(&mut c, launcher.path());
            assert_eq!(Path::new(&c.exe), selected);
        }
    }

    #[test]
    fn quotes_windows_arguments_and_builds_env_block() {
        assert_eq!(quote_arg("warm"), "warm");
        assert_eq!(quote_arg("--used"), "--used");
        assert_eq!(quote_arg(r"C:\My Games\victory.exe"), r#""C:\My Games\victory.exe""#);
        assert_eq!(quote_arg(r#"a "b" c\"#), r#""a \"b\" c\\""#);

        let mut env = BTreeMap::new();
        env.insert("B".into(), ("B".into(), "2".into()));
        env.insert("A".into(), ("a".into(), "1".into()));
        let block = env_block(&env);
        let decoded = String::from_utf16(&block).unwrap();
        assert_eq!(decoded, "a=1\0B=2\0\0");
    }

    #[test]
    fn spawns_child_in_new_console_without_os_error_50() {
        let mut env = BTreeMap::new();
        for (k, v) in std::env::vars_os() {
            let name = k.to_string_lossy().into_owned();
            env.insert(name.to_uppercase(), (name, v.to_string_lossy().into_owned()));
        }
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
        let code = run_in_new_console(Path::new(&comspec), &["/c", "exit", "0"], &env, Path::new(""))
            .expect("CreateProcessW with CREATE_NEW_CONSOLE should not fail with os error 50");
        assert_eq!(code, 0);
    }

    #[test]
    fn parses_cache_status_and_progress_lines() {
        assert_eq!(
            parse_cache_status("CACHE_STATUS shaders_fresh=0 shaders_any=0 shaders_count=0 used_total=0 used_missing=0 known_total=0 known_missing=0 fp=abc"),
            Some(CacheHealth::Cold)
        );
        let stale = parse_cache_status(
            "CACHE_STATUS shaders_fresh=0 shaders_any=1 shaders_count=0 used_total=2100 used_missing=1842 known_total=84000 known_missing=84000 fp=abc",
        )
        .unwrap();
        assert!(matches!(stale, CacheHealth::NeedsWork(_)));
        assert!(stale.needs_shaders() && stale.needs_warm());

        let warm = parse_cache_status(
            "CACHE_STATUS shaders_fresh=1 shaders_any=1 shaders_count=15000 used_total=2100 used_missing=0 known_total=84000 known_missing=81900 fp=abc",
        )
        .unwrap();
        assert!(matches!(warm, CacheHealth::Warm(_)));
        assert!(!warm.needs_shaders() && !warm.needs_warm());

        let p = parse_progress("PROGRESS shaders 18 42 14200 12", Job::Shaders, 1, 2).unwrap();
        assert_eq!((p.step, p.steps, p.done, p.total), (1, 2, 18, 42));
        assert!(p.detail.contains("14,200") && p.detail.contains("18 / 42") && p.detail.contains("12s"));

        let w = parse_progress("PROGRESS warm 1280 2000 420 860 75", Job::Warm, 2, 2).unwrap();
        assert_eq!((w.done, w.total), (1280, 2000));
        assert!(w.detail.contains("1,280 / 2,000") && w.detail.contains("420 cached") && w.detail.contains("1m 15s"));
    }

    #[test]
    fn the_median_frame_rate_of_a_log() {
        let log = "02:28:01 frame 120: 31.2 fps, 32.1 ms\n\
                   02:28:02 frame 240: 58.0 fps, 17.2 ms\n\
                   something else, 60 fps, not a frame line\n\
                   02:28:03 frame 360: 59.5 fps, 16.8 ms\n";
        assert_eq!(median_fps(log), Some(58.0));
        assert_eq!(median_fps("02:28:03 a: 40.0 fps, x\n02:28:04 a: 50.0 fps, x\n"), Some(45.0));
        assert_eq!(median_fps("no frames\n"), None);
    }

    #[test]
    fn logs_and_recordings_are_named_as_the_scripts_name_them() {
        let home = Path::new(r"C:\Users\x\AppData\Local\revictory");
        let stamp = [2026, 12, 5, 2, 28, 1];
        let hw = Choices { rt: 2, record: true, ..Choices::default() };
        assert_eq!(log_path(home, &hw, stamp), home.join(r"logs\play-20261205-022801-fast-softpages-hwrt.log"));
        assert_eq!(log_path(home, &Choices::default(), stamp), home.join(r"logs\play-20261205-022801-fast-softpages.log"));
        assert_eq!(record_path(home, &hw, stamp), home.join(r"rec\drive-1205-022801.txt"));
        let elsewhere = Choices { rec_dir: r#""D:\victory-runs\rec""#.into(), ..hw };
        assert_eq!(record_path(home, &elsewhere, stamp), Path::new(r"D:\victory-runs\rec\drive-1205-022801.txt"));
        assert!(preparation(&Choices::default()).is_empty());
        assert_eq!(preparation(&Choices { prepare: 1, ..Choices::default() }), [Job::Warm]);
        assert_eq!(preparation(&Choices { prepare: 2, ..Choices::default() }), [Job::Shaders, Job::Warm]);
    }

    /// What `victory launcher --preset <p> --print` shows (nothing is
    /// written or started).
    #[test]
    fn print_shows_the_runtime_its_arguments_and_every_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walk-hw.txt");
        std::fs::write(
            &path,
            "name=walk-hw\nvictory=D:\\builds\\victory-plain.exe\nrt=hardware\nadapter=RX 9070\ncap=60\nrecord=1\n\
             rec_dir=D:\\victory-runs\\rec\nprepare=warm\nthreads=script\nseries_s=0\n",
        )
        .unwrap();
        let p = presets::find(dir.path(), "walk-hw").unwrap();
        let own = Choices { exe: r"C:\Games\GTA6\game_scarlett_master.exe".into(), framegen: true, ..Choices::default() };
        let c = with_game(&p, &own);
        let text = describe_run(&c, Some(&p)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("preset: walk-hw ("), "{text}");
        assert!(lines[1].starts_with(r"runtime: D:\builds\victory-plain.exe"), "{text}");
        assert!(lines[2].starts_with("before: warm --used --progress"), "{text}");
        assert_eq!(lines[3], r"arguments: run C:\Games\GTA6\game_scarlett_master.exe --execute", "{text}");
        assert!(lines[4].starts_with("working folder: "), "{text}");
        let settings: Vec<&str> = lines[5..].to_vec();
        let mut sorted = settings.clone();
        sorted.sort();
        assert_eq!(settings, sorted, "sorted");
        let get = |k: &str| settings.iter().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or("(unset)");
        assert_eq!(get("VICTORY_HW_RT"), "1");
        assert_eq!(get("VICTORY_D3D12_ADAPTER"), "RX 9070");
        assert_eq!(get("VICTORY_FRAME_INTERVAL_MS"), "16.667");
        assert_eq!(get("VICTORY_THIN_THREADS"), "12");
        assert_eq!(get("VICTORY_WIDE_THREADS"), "(unset)");
        assert_eq!(get("VICTORY_FSR_FRAMEGEN"), "0", "the preset's, not the user's");
        assert_eq!(get("VICTORY_GAME_DIR"), r"C:\Games\GTA6");
        assert!(get("VICTORY_LOG_FILE").ends_with("-fast-softpages-hwrt.log"), "{text}");
        assert!(get("VICTORY_INPUT_RECORD").starts_with(r"D:\victory-runs\rec\drive-"), "{text}");
    }
}
