//! The gate: a run's log judged (`gate-report`) and runs compared
//! (`gate-compare`). `scripts/gate.ps1` makes the runs; docs/gate.md.

mod compare;
mod json;
mod report;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub use compare::Options as CompareOptions;
#[cfg(windows)]
pub(crate) use json::Json;
pub use report::{MAX_FRAME_GAP_S, MIN_PLAY_S, Thresholds};

/// Writes a summary or comparison where the user asked; never into the
/// repository (it names the run's files and settings).
fn write_json(path: &Path, value: &json::Json) -> Result<()> {
    victory_core::ensure_outside_repo(path)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, value.pretty()).with_context(|| format!("writing {}", path.display()))
}

/// `victory gate-report`: prints the summary, writes `--json`, and ends with
/// the verdict's exit code (PASS 0, FAIL 2, ERROR 3).
pub fn run_report(log: &Path, json_out: Option<&Path>, thresholds: &Thresholds) -> Result<i32> {
    let bytes = std::fs::read(log).with_context(|| format!("reading {}", log.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let summary = report::summarise(&log.display().to_string(), &text, thresholds);
    print!("{}", summary.text());
    if let Some(out) = json_out {
        write_json(out, &summary.to_json())?;
        println!("summary      {}", out.display());
    }
    Ok(summary.verdict.exit_code())
}

/// `victory gate-compare`: prints the comparison or why it is refused, and
/// ends with 0, or 2 when refused.
pub fn run_compare(files: &[PathBuf], json_out: Option<&Path>, options: &CompareOptions) -> Result<i32> {
    let mut summaries = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        let value = json::Json::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
        summaries.push((f.display().to_string(), value));
    }
    let outcome = compare::compare(&summaries, options).map_err(anyhow::Error::msg)?;
    print!("{}", outcome.text);
    if let Some(out) = json_out {
        write_json(out, &outcome.json)?;
    }
    Ok(if outcome.refused { 2 } else { 0 })
}
