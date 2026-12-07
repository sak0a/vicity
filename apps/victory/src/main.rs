//! `victory`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

#[cfg(windows)]
mod adapters;
mod census;
mod gate;
mod inspect;
#[cfg(windows)]
mod launcher;
#[cfg(all(windows, feature = "diagnostics"))]
mod replay;
mod rpf_scan;
mod run;
mod shader;
mod translate;
#[cfg(windows)]
mod warm;

use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "victory",
    version,
    about = "Run an Xbox Series title natively on Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the configured
    /// game and test-title directories.
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found and show why paths were skipped.
        #[arg(short, long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
        /// Count every opcode use by signature (encoding form, operand
        /// kinds, modifiers: `victory_shader::gfx10::signature`) into this
        /// file, tab-separated: uses, programs, an example program
        /// (hash and stage), signature; most used first.
        #[arg(long)]
        ops: Option<PathBuf>,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    ///
    /// VICTORY_HOST_WAVE overrides the host wave width, including with --warm.
    /// VICTORY_HOST_MAX_WAVE is a compatibility alias. When both values are
    /// valid, VICTORY_HOST_WAVE takes precedence. Zero means unknown width.
    /// For ordinary translation, VICTORY_HOST_RDNA=1 selects RDNA float settings.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`VICTORY_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// Worker threads (default: every logical core).
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// Warm the run's shader cache: a file of shader hashes (the 16
        /// hex digits a run's log names a shader by, anywhere in a line);
        /// the containers with those hashes are translated into the
        /// cache and nothing else is done. Set `VICTORY_HOST_WAVE` and
        /// `VICTORY_VIEW_LIMIT` to what the run's log says of the host.
        #[arg(long)]
        warm: Option<PathBuf>,
    },
    /// Translate every shader found (as `translate` finds them) into the
    /// shader cache, so that no run has to: a few minutes, once per version
    /// of the translator. Translations an earlier build of the same version
    /// cached are made again, and those that came out different counted.
    /// In diagnostics builds, VICTORY_LOG=debug shows skipped paths.
    Shaders {
        paths: Vec<PathBuf>,
        /// Worker threads (default: every logical core).
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// Also write every shader that does not translate to this file,
        /// one line each: hash, where it was found, why.
        #[arg(long)]
        list: Option<PathBuf>,
        /// Emit machine-readable `PROGRESS` lines for the launcher UI.
        #[arg(long, hide = true)]
        progress: bool,
    },
    /// Make the host pipelines of every pipeline the title ever created
    /// (runs with `VICTORY_PIPELINE_BOOK=1` write them down), so that the
    /// driver's cache on disk has them before a run needs one: once per change
    /// of the translator or the driver. Goes on where it was stopped.
    ///
    /// Pipelines that crash or hang the compiler are listed in `warm-bad.txt`
    /// with the current fingerprint and retried automatically after a driver
    /// or translator change. Set `VICTORY_WARM_BAD=0` to ignore `warm-bad.txt`
    /// for this invocation.
    #[cfg(windows)]
    Warm {
        /// Pipelines made at once (default: two thirds of the logical cores),
        /// on threads of at most 8 processes: AMD's driver keeps what only 10
        /// processes of one executable compile at a time where the runs read
        /// it (`VICTORY_WARM_PROCESSES` sets the processes).
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// At most this many pipelines.
        #[arg(long)]
        limit: Option<usize>,
        /// Retry pipelines already made or listed in `warm-bad.txt` too.
        #[arg(long)]
        again: bool,
        /// Only the pipelines earlier runs drew with.
        #[arg(long)]
        used: bool,
        /// (What the processes it starts are given.)
        #[arg(long, hide = true)]
        these: Option<String>,
        /// (Threads such a process makes them on.)
        #[arg(long, hide = true, default_value_t = 1)]
        threads: usize,
        /// Report shader & pipeline cache freshness and exit.
        #[arg(long, hide = true)]
        check: bool,
        /// Emit machine-readable `PROGRESS` lines for the launcher UI.
        #[arg(long, hide = true)]
        progress: bool,
    },
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory).
        #[arg(long, value_enum, default_value_t = Console::SeriesX)]
        console: Console,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Run a captured frame's GPU work again (diagnostics builds; see
    /// docs/replay.md).
    #[cfg(all(windows, feature = "diagnostics"))]
    Replay(replay::Replay),
    /// Inflate every entry stream of one of the title's RPF9 archives (names
    /// are not known: streams are listed by offset) into a folder of yours.
    RpfScan {
        archive: PathBuf,
        /// Folder for index.txt, labels.tsv and the streams written.
        #[arg(long)]
        out: PathBuf,
        /// Write the streams holding this text, or this `0x`-prefixed
        /// little-endian u32 (a label or name hash); repeatable.
        #[arg(long)]
        find: Vec<String>,
        /// Write every stream.
        #[arg(long)]
        all: bool,
        /// List the labels of every text database found (hash, string).
        #[arg(long)]
        labels: bool,
    },
    /// Show the resolved configuration and check it.
    Config,
    /// Judge one run's log: PASS, FAIL or ERROR with the reasons, and the
    /// numbers (docs/gate.md). Exit code: 0 PASS, 2 FAIL, 3 ERROR.
    GateReport {
        log: PathBuf,
        /// Also write the summary as JSON here (outside the repository).
        #[arg(long)]
        json: Option<PathBuf>,
        /// Seconds in gameplay a run needs to pass.
        #[arg(long, default_value_t = gate::MIN_PLAY_S)]
        min_play_s: f64,
        /// Minimum fifth-percentile FPS across measured gameplay windows.
        #[arg(long)]
        min_p5_fps: Option<f64>,
        /// Seconds of gameplay left out of the frame statistics (warm-up).
        #[arg(long, default_value_t = 0.0)]
        skip_s: f64,
        /// The longest a run may go without a frame line in gameplay.
        #[arg(long, default_value_t = gate::MAX_FRAME_GAP_S)]
        max_gap_s: f64,
        /// Do not fail a run whose end the gate did not ask for (a log of
        /// play.ps1 or the launcher).
        #[arg(long)]
        allow_unrequested_exit: bool,
        /// Do not fail a run the gate's memory stop ended.
        #[arg(long)]
        allow_memory_stop: bool,
    },
    /// Compare gate summaries in A/B pairs (a1 b1 a2 b2 ...): refuses runs
    /// that differ in more than the one intended thing. Exit code 2 when
    /// refused.
    GateCompare {
        #[arg(required = true)]
        summaries: Vec<PathBuf>,
        /// What A and B are meant to differ in: `build` and/or setting
        /// names, comma-separated (default: any one difference other than
        /// the frame cap, VICTORY_FRAME_INTERVAL_MS, which must be named).
        #[arg(long)]
        intended: Option<String>,
        /// Compare FAIL runs too.
        #[arg(long)]
        allow_fail: bool,
        /// Compare even when refused (the reasons become warnings).
        #[arg(long)]
        force: bool,
        /// Also write the comparison as JSON here (outside the repository).
        #[arg(long)]
        json: Option<PathBuf>,
        /// Compare runs that rendered on different adapters (the summary's
        /// adapter.name) without forcing everything else.
        #[arg(long)]
        allow_other_adapters: bool,
    },
    /// List the graphics adapters (index, name, ids, dedicated memory,
    /// software or not, outputs), the one the layer would render on with
    /// this environment (`VICTORY_D3D12_ADAPTER`) and the one that owns the
    /// desktop's primary output. Makes no D3D12 device (docs/gate.md).
    #[cfg(windows)]
    Adapters {
        /// Print JSON instead (scripts/gate.ps1's pre-flight reads it).
        #[arg(long)]
        json: bool,
    },
    /// The launcher's window (what `victory` without arguments shows), with
    /// a preset chosen; or a preset started at once, or printed.
    #[cfg(windows)]
    Launcher {
        /// A preset: its name (a file in %LOCALAPPDATA%\revictory\presets,
        /// with or without .txt, or the `name=` of one there) or a file's
        /// path.
        #[arg(long)]
        preset: Option<String>,
        /// Start it at once, as the Start button does (the window shows the
        /// progress and the checks as usual).
        #[arg(long)]
        start: bool,
        /// Print the runtime build, its arguments and every VICTORY_
        /// setting the game would get, sorted, and exit.
        #[arg(long, conflicts_with = "start")]
        print: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

fn parse_jobs(value: &str) -> Result<usize, &'static str> {
    value
        .parse::<NonZeroUsize>()
        .map(NonZeroUsize::get)
        .map_err(|_| "expected a worker count of 1 or more")
}

fn main() -> Result<()> {
    // Both Explorer and the Windows audio recorder start without arguments.
    #[cfg(windows)]
    if std::env::args_os().len() <= 1 {
        victory_core::logging::init("info");
        if victory_hle::modules::audio::capture::child() {
            return Ok(());
        }
        return launcher::run();
    }
    let cli = Cli::parse();
    // Opening VICTORY_LOG_FILE for runtime logging would truncate the report input
    // if both paths name the same file.
    if !matches!(cli.command, Command::GateReport { .. }) {
        victory_core::logging::init("info");
    }
    match cli.command {
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
            ops,
        } => shader::run(paths, verbose || disasm, disasm, ops),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
            warm,
        } => {
            // `VICTORY_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            if let Some(n) = std::env::var("VICTORY_VIEW_LIMIT").ok().and_then(|v| v.parse().ok()) {
                victory_shader::emit::set_view_heap_limit(n);
            }
            let wave = translate::host_wave::select(
                std::env::var_os("VICTORY_HOST_WAVE").as_deref(),
                std::env::var_os("VICTORY_HOST_MAX_WAVE").as_deref(),
                |message| eprintln!("{message}"),
            );
            if let Some(file) = warm {
                return translate::warm(paths, &file, jobs, wave);
            }
            translate::run(paths, validate, pipelines, list, jobs, wave)
        }
        Command::Shaders { paths, jobs, list, progress } => translate::precompile(paths, jobs, list, progress),
        #[cfg(windows)]
        Command::Warm { jobs, limit, again, used, these, threads, check, progress } => {
            if check {
                warm::check_status()
            } else {
                warm::run(jobs, limit, again, used, these, threads, progress)
            }
        }
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            title_args,
        } => {
            victory_hle::runtime::set_title_args(title_args);
            run::run(&exe, unimplemented, strict, execute, console)
        }
        #[cfg(all(windows, feature = "diagnostics"))]
        Command::Replay(options) => replay::run(options),
        Command::RpfScan { archive, out, find, all, labels } => rpf_scan::run(&archive, &out, &find, all, labels),
        Command::Config => show_config(),
        Command::GateReport {
            log,
            json,
            min_play_s,
            min_p5_fps,
            skip_s,
            max_gap_s,
            allow_unrequested_exit,
            allow_memory_stop,
        } => {
            anyhow::ensure!(min_p5_fps.is_none_or(|v| v.is_finite() && v > 0.0), "--min-p5-fps requires a positive finite number");
            let thresholds = gate::Thresholds {
                min_p5_fps,
                min_play_s,
                skip_s,
                max_gap_s,
                require_gate_stop: !allow_unrequested_exit,
                fail_on_memory_stop: !allow_memory_stop,
            };
            let code = gate::run_report(&log, json.as_deref(), &thresholds)?;
            std::process::exit(code)
        }
        Command::GateCompare { summaries, intended, allow_fail, force, json, allow_other_adapters } => {
            let options = gate::CompareOptions { intended, allow_fail, force, allow_other_adapters };
            let code = gate::run_compare(&summaries, json.as_deref(), &options)?;
            std::process::exit(code)
        }
        #[cfg(windows)]
        Command::Adapters { json } => adapters::run(json),
        #[cfg(windows)]
        Command::Launcher { preset, start, print } => launcher::command(preset, start, print),
    }
}

fn show_config() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let status = |p: &Option<PathBuf>| match p {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    println!(
        "config file : {}",
        cfg.source
            .as_ref()
            .map_or("(none)".into(), |p| p.display().to_string())
    );
    println!("game_dir    : {}", status(&cfg.game_dir));
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    for t in &cfg.test_titles {
        println!("test_title  : {}", status(&Some(t.clone())));
    }
    check_policy(
        cfg.game_dir
            .iter()
            .chain(&cfg.test_titles)
            .chain([&cfg.cache_dir, &cfg.data_dir]),
    )
}

/// Each path that breaks the repository rule, on stderr; an error (so a
/// non-zero exit) when there is one, as the commands that use them stop.
fn check_policy<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<()> {
    let mut violations = 0;
    for p in paths {
        if let Err(e) = victory_core::ensure_outside_repo(p) {
            eprintln!("POLICY VIOLATION: {e}");
            violations += 1;
        }
    }
    anyhow::ensure!(violations == 0, "{violations} policy violation(s)");
    Ok(())
}

/// Paths given on the command line, or the configured game + test titles.
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let cfg = victory_core::Config::load()?;
    let all: Vec<PathBuf> = cfg.game_dir.into_iter().chain(cfg.test_titles).collect();
    anyhow::ensure!(
        !all.is_empty(),
        "no paths given and none configured (see victory.example.toml)"
    );
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_check_fails_on_a_path_inside_the_repo() {
        let outside = tempfile::tempdir().unwrap();
        let outside = outside.path().to_path_buf();
        let inside = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cache");
        assert!(check_policy([&outside]).is_ok());
        let err = check_policy([&outside, &inside, &inside]).unwrap_err();
        assert_eq!(err.to_string(), "2 policy violation(s)");
    }
}
