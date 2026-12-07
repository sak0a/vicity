//! Offline DXIL comparison inspired by Pavan Rikhi's larpcity/larp#2507.
use super::Validator;
use super::{Checks, Tally, host_wave, translate_programs};
use crate::shader::{MAX_FILE, Source, sources};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use victory_shader::{Container, FourCC, emit, native_programs};

#[derive(Clone, Copy, ValueEnum)]
enum Host {
    Wave32,
    Wave64,
}

impl Host {
    fn profile(self) -> (&'static str, u32, bool) {
        match self {
            Self::Wave32 => ("wave32", 32, false),
            Self::Wave64 => ("wave64", 64, true),
        }
    }
}

#[derive(Args)]
pub(crate) struct Pass {
    /// One local file understood by the translate scanner.
    input: PathBuf,
    #[arg(long, value_enum)]
    host: Host,
    #[arg(long)]
    time: bool,
    /// Check emitted DXIL with the offline validator.
    #[arg(long)]
    validate: bool,
}

fn read_input(path: &Path, limit: u64) -> Result<Vec<u8>> {
    ensure!(path.metadata()?.is_file(), "expected a regular file");
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    ensure!(metadata.len() <= limit, "file exceeds {limit} bytes");
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "file exceeds {limit} bytes");
    Ok(data)
}

impl Pass {
    pub(crate) fn run(self) -> Result<()> {
        let (profile, lanes, rdna) = self.host.profile();
        host_wave::install(Some(lanes));
        emit::set_host_rdna(rdna);
        if let Ok(limit) = std::env::var("VICTORY_VIEW_LIMIT") {
            emit::set_view_heap_limit(limit.parse().context("invalid VICTORY_VIEW_LIMIT")?);
        }
        let data = read_input(&self.input, MAX_FILE)
            .with_context(|| format!("reading shader file {}", self.input.display()))?;
        if let Some(dir) = std::env::var_os("VICTORY_EMIT_DUMP") {
            victory_core::ensure_outside_repo(Path::new(&dir))?;
        }
        println!("AB1\theader\t{profile}\t{}", blake3::hash(&data));
        let mut count = 0usize;
        let mut checks = Checks {
            keep: None,
            validator: self
                .validate
                .then(|| {
                    Validator::load(Validator::default_path().as_deref())
                        .map_err(anyhow::Error::msg)
                })
                .transpose()?,
            host: None,
        };
        for source in sources(&data) {
            let key = match &source {
                Source::Raw { offset, .. } => format!("raw@{offset:x}"),
                Source::Packed(record) => format!("packed@{:x}", record.offset),
            };
            let mut row = |suffix: &str, outcome: &str, nanos: u128, validation: &str| {
                count += 1;
                println!("AB1\trow\t{key}/{suffix}\t{outcome}\t{nanos}\t{validation}");
            };
            let Some(bytes) = source.bytes() else {
                row("container", "failed corrupt record", 0, "skipped");
                continue;
            };
            let decoded = Container::parse(&bytes).and_then(|container| {
                let part = container
                    .part(FourCC::DXIL)
                    .or(container.part(FourCC::ACCC))
                    .ok_or(victory_shader::ShaderError::Malformed(
                        "missing DXIL or ACCC",
                    ))?;
                let programs = native_programs(part.data)?;
                Ok((container, programs))
            });
            let (container, programs) = match decoded {
                Ok((container, programs)) if !programs.is_empty() => (container, programs),
                Ok(_) => {
                    row("container", "failed no native programs", 0, "skipped");
                    continue;
                }
                Err(e) => {
                    row("container", &format!("failed {e}"), 0, "skipped");
                    continue;
                }
            };
            for (index, program) in programs.into_iter().enumerate() {
                let suffix = format!("{index}-{:?}", program.stage);
                let mut tally = Tally::default();
                let mut output = None;
                let start = self.time.then(Instant::now);
                let elapsed = || start.map_or(0, |t| t.elapsed().as_nanos());
                translate_programs(
                    &container,
                    [program],
                    &String::new,
                    &mut tally,
                    &mut checks,
                    |_, _, _, shader| {
                        let dxil = &shader.dxil;
                        let ns = elapsed();
                        output = Some((format!("dxil {} {}", dxil.len(), blake3::hash(dxil)), ns));
                    },
                );
                let validation = match (output.is_some(), self.validate, tally.failed.is_empty()) {
                    (false, _, _) | (_, false, _) => "skipped",
                    (_, _, true) => "valid",
                    (_, _, false) => "rejected",
                };
                let (outcome, ns) = output.unwrap_or_else(|| {
                    let ns = elapsed();
                    let reasons: Vec<_> = tally.failed.into_keys().collect();
                    if reasons.is_empty() {
                        return ("no emitter".into(), ns);
                    }
                    let reason = reasons.join(", ");
                    (
                        format!("failed {reason}").replace(['\n', '\r', '\t'], " "),
                        ns,
                    )
                });
                row(&suffix, &outcome, ns, validation);
            }
        }
        println!("AB1\tend\t{count}");
        Ok(())
    }
}

#[derive(Args)]
pub(crate) struct Compare {
    input: PathBuf,
    /// New report file outside the repository.
    #[arg(long)]
    report: PathBuf,
    /// Baseline victory executable with translate-pass support.
    #[arg(long)]
    baseline: PathBuf,
    /// Candidate executable. The default runs the current executable.
    #[arg(long)]
    candidate: Option<PathBuf>,
    /// Run only this profile (default runs both).
    #[arg(long, value_enum)]
    host: Option<Host>,
    /// Report per-program translation times and totals, in nanoseconds.
    #[arg(long)]
    time: bool,
    /// Check emitted DXIL with the offline validator.
    #[arg(long)]
    validate: bool,
    /// Return a failure status on any output or coverage difference (A/A).
    #[arg(long)]
    expect_equal: bool,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Dxil(usize, blake3::Hash),
    Failed(String),
    NoEmitter,
}

struct Row {
    outcome: Outcome,
    nanos: u128,
    validation: String,
}

struct Listing {
    input: blake3::Hash,
    rows: BTreeMap<String, Row>,
}

fn parse(text: &str, profile: &str, validate: bool) -> Result<Listing> {
    let mut records = text.lines().filter_map(|line| line.strip_prefix("AB1\t"));
    let header = records.next().context("missing translate-pass header")?;
    let hash = header
        .strip_prefix(&format!("header\t{profile}\t"))
        .context("unexpected host or header")?;
    let input = blake3::Hash::from_hex(hash)?;
    let mut rows = BTreeMap::new();
    while let Some(record) = records.next() {
        if let Some(count) = record.strip_prefix("end\t") {
            ensure!(
                count.parse::<usize>()? == rows.len()
                    && !rows.is_empty()
                    && records.next().is_none(),
                "empty or incomplete pass"
            );
            return Ok(Listing { input, rows });
        }
        let fields: Vec<_> = record.split('\t').collect();
        let ["row", key, value, ns, validation] = fields.as_slice() else {
            anyhow::bail!("invalid result row")
        };
        let outcome = if *value == "no emitter" {
            Outcome::NoEmitter
        } else if let Some(reason) = value.strip_prefix("failed ") {
            Outcome::Failed(reason.into())
        } else {
            let (size, digest) = value
                .strip_prefix("dxil ")
                .and_then(|s| s.split_once(' '))
                .context("invalid DXIL row")?;
            Outcome::Dxil(size.parse()?, blake3::Hash::from_hex(digest)?)
        };
        ensure!(
            match (&outcome, validate) {
                (Outcome::Dxil(..), true) => matches!(*validation, "valid" | "rejected"),
                _ => *validation == "skipped",
            },
            "validator outcome inconsistent with translation or requested checks"
        );
        ensure!(
            rows.insert(
                (*key).to_owned(),
                Row {
                    outcome,
                    nanos: ns.parse()?,
                    validation: (*validation).into()
                }
            )
            .is_none(),
            "duplicate program {key}"
        );
    }
    anyhow::bail!("incomplete pass")
}

impl Compare {
    fn collect(&self, exe: &Path, profile: &str, validator: Option<&Path>) -> Result<Listing> {
        let mut cmd = Command::new(exe);
        cmd.arg("translate-pass").arg("--host").arg(profile);
        cmd.env_remove("VICTORY_EMIT_DUMP")
            .env_remove("VICTORY_LOG_FILE")
            .env_remove("VICTORY_SHADER_CENSUS");
        if let Some(path) = validator {
            cmd.arg("--validate").env("VICTORY_DXIL", path);
        }
        if self.time {
            cmd.arg("--time");
        }
        let output = cmd
            .arg("--")
            .arg(&self.input)
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("starting {}", exe.display()))?;
        ensure!(
            output.status.success(),
            "{} exited with {}",
            exe.display(),
            output.status
        );
        parse(std::str::from_utf8(&output.stdout)?, profile, self.validate)
    }

    pub(crate) fn run(self) -> Result<()> {
        let candidate = self
            .candidate
            .clone()
            .map_or_else(std::env::current_exe, Ok)?;
        let validator = if self.validate {
            let path = Validator::default_path()
                .context("set VICTORY_DXIL to the validator DLL for both passes")?;
            let path = path.canonicalize().with_context(|| {
                format!(
                    "resolving {}: set VICTORY_DXIL to a validator DLL",
                    path.display()
                )
            })?;
            ensure!(
                path.is_file(),
                "set VICTORY_DXIL to a regular DLL file: {}",
                path.display()
            );
            Some(path)
        } else {
            None
        };
        victory_core::ensure_outside_repo(&self.report)?;
        let mut report = std::io::BufWriter::new(std::fs::File::create_new(&self.report)?);
        writeln!(
            report,
            "baseline {:?} candidate {:?} validation {}",
            self.baseline, candidate, self.validate
        )?;
        if let Some(path) = &validator {
            let bytes = std::fs::read(path)
                .with_context(|| format!("reading validator {}", path.display()))?;
            writeln!(report, "validator {path:?} blake3 {}", blake3::hash(&bytes))?;
        }
        let mut input_digest = None;
        let mut differences = 0usize;
        for host in self
            .host
            .map_or_else(|| vec![Host::Wave32, Host::Wave64], |h| vec![h])
        {
            let profile = host.profile().0;
            let base = self.collect(&self.baseline, profile, validator.as_deref())?;
            let head = self.collect(&candidate, profile, validator.as_deref())?;
            ensure!(
                base.input == head.input && *input_digest.get_or_insert(base.input) == head.input,
                "input bytes changed between passes"
            );
            let mut counts = BTreeMap::new();
            let keys: BTreeSet<_> = base.rows.keys().chain(head.rows.keys()).collect();
            for key in keys {
                let a = base.rows.get(key);
                let b = head.rows.get(key);
                let left = a.map(|r| &r.outcome);
                let right = b.map(|r| &r.outcome);
                if let Some(change) = difference(left, right) {
                    differences += 1;
                    *counts.entry(change).or_insert(0usize) += 1;
                    match (left, right) {
                        (Some(Outcome::Dxil(a, ha)), Some(Outcome::Dxil(b, hb))) => writeln!(
                            report,
                            "{profile} {key} DXIL {ha} -> {hb}, {a} -> {b} bytes ({:+})",
                            *b as i128 - *a as i128
                        )?,
                        _ => writeln!(report, "{profile} {key} {change}: {left:?} -> {right:?}")?,
                    }
                }
                if let (Some(a), Some(b)) = (a, b)
                    && matches!(a.outcome, Outcome::Dxil(..))
                    && matches!(b.outcome, Outcome::Dxil(..))
                    && a.validation != b.validation
                {
                    differences += 1;
                    *counts.entry("validator changed").or_insert(0) += 1;
                    writeln!(
                        report,
                        "{profile} {key} validator {} -> {}",
                        a.validation, b.validation
                    )?;
                }
                if self.time {
                    writeln!(
                        report,
                        "{profile} {key} translation_ns {:?} -> {:?}",
                        a.map(|r| r.nanos),
                        b.map(|r| r.nanos)
                    )?;
                }
            }
            let failures = |pass: &Listing| {
                pass.rows
                    .values()
                    .filter(|row| matches!(row.outcome, Outcome::Failed(_)))
                    .count()
            };
            writeln!(
                report,
                "{profile} input {} baseline {} ({} failed), candidate {} ({} failed), {} differences {counts:?}",
                base.input,
                base.rows.len(),
                failures(&base),
                head.rows.len(),
                failures(&head),
                counts.values().sum::<usize>()
            )?;
            let emitted = |pass: &Listing| {
                pass.rows
                    .values()
                    .filter(|row| matches!(row.outcome, Outcome::Dxil(..)))
                    .count()
            };
            writeln!(
                report,
                "{profile} emitted {} -> {}",
                emitted(&base),
                emitted(&head)
            )?;
            ensure!(
                !self.expect_equal || emitted(&base) > 0,
                "A/A baseline emitted no DXIL for {profile}"
            );
            if self.validate {
                let rejected = |pass: &Listing| {
                    pass.rows
                        .values()
                        .filter(|r| r.validation == "rejected")
                        .count()
                };
                writeln!(
                    report,
                    "{profile} validator rejected {} -> {}",
                    rejected(&base),
                    rejected(&head)
                )?;
            }
            if self.time {
                let total = |pass: &Listing| pass.rows.values().map(|r| r.nanos).sum::<u128>();
                writeln!(
                    report,
                    "{profile} total translation_ns {} -> {}",
                    total(&base),
                    total(&head)
                )?;
            }
        }
        writeln!(report, "complete: {differences} differences")?;
        report.flush()?;
        println!(
            "{differences} differences; report {}",
            self.report.display()
        );
        ensure!(
            !self.expect_equal || differences == 0,
            "{differences} differences across selected profiles"
        );
        Ok(())
    }
}

fn difference(a: Option<&Outcome>, b: Option<&Outcome>) -> Option<&'static str> {
    use Outcome::{Dxil, Failed};
    if a == b {
        return None;
    }
    Some(match (a, b) {
        (None, _) => "added",
        (_, None) => "removed",
        (Some(Failed(_)), Some(Failed(_))) => "failure changed",
        (_, Some(Failed(_))) => "failure gained",
        (Some(Failed(_)), _) => "failure lost",
        (Some(Dxil(..)), Some(Dxil(..))) => "DXIL changed",
        _ => "emission coverage changed",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_limit_includes_exact_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        std::fs::write(&file, b"abcd").unwrap();
        assert_eq!(read_input(&file, 4).unwrap(), b"abcd");
        assert!(read_input(&file, 3).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(read_input(&link, 4).unwrap(), b"abcd");
        }
    }

    #[test]
    fn compares_dxil_bytes_and_failure_transitions() {
        let a = Outcome::Dxil(3, blake3::hash(b"one"));
        let b = Outcome::Dxil(3, blake3::hash(b"two"));
        let failure = Outcome::Failed("synthetic refusal".into());
        assert_eq!(difference(Some(&a), Some(&a)), None);
        assert_eq!(difference(Some(&a), Some(&b)), Some("DXIL changed"));
        assert_eq!(difference(Some(&a), Some(&failure)), Some("failure gained"));
        assert_eq!(difference(Some(&failure), Some(&a)), Some("failure lost"));
        assert_eq!(difference(None, Some(&failure)), Some("added"));
        assert_eq!(difference(Some(&a), None), Some("removed"));
    }

    #[test]
    fn parses_complete_pass_only_and_preserves_repeated_stages() {
        let hash = blake3::hash(b"synthetic");
        let header = format!("AB1\theader\twave32\t{hash}\n");
        let first = format!("AB1\trow\traw@0/0-Ps\tdxil 9 {hash}\t5\tvalid\n");
        let second = "AB1\trow\traw@0/1-Ps\tfailed synthetic\t2\tskipped\n";
        let pass = format!("{header}{first}{second}AB1\tend\t2\n");
        let rows = parse(&pass, "wave32", true).unwrap().rows;
        assert_eq!(rows["raw@0/0-Ps"].outcome, Outcome::Dxil(9, hash));
        assert_eq!(rows["raw@0/1-Ps"].nanos, 2);
        for bad in [
            format!("{header}{first}"),
            format!("{header}AB1\tend\t0"),
            format!("{header}{first}{first}AB1\tend\t2"),
            format!("{header}{first}AB1\tend\t2"),
        ] {
            assert!(parse(&bad, "wave32", true).is_err());
        }
        assert!(parse(&pass, "wave64", true).is_err());
        assert!(parse(&pass, "wave32", false).is_err());
        let rejected = pass.replace("\tvalid\n", "\trejected\n");
        let rejected = parse(&rejected, "wave32", true).unwrap();
        assert_eq!(rejected.rows["raw@0/0-Ps"].validation, "rejected");
        assert_eq!(
            rejected.rows["raw@0/0-Ps"].outcome,
            rows["raw@0/0-Ps"].outcome
        );
    }
}
