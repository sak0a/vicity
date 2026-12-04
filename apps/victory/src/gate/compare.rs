//! `victory gate-compare`: A/B pairs of gate summaries, compared only when
//! they differ in one intended thing.
//!
//! Pure: summaries in, an [`Outcome`] out.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::json::Json;
use super::report::{FRAME_CAP_SETTING, PER_RUN_SETTINGS, SCHEMA};

/// How far a run's time in gameplay may be from the median of all the runs
/// compared (a run that played half as long measured something else).
pub const MAX_PLAY_SPREAD: f64 = 0.20;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// What A and B are meant to differ in: `build` and/or setting names
    /// (comma-separated). Without it, at most one difference is accepted.
    pub intended: Option<String>,
    /// Compare FAIL runs too (an ERROR run never is).
    pub allow_fail: bool,
    /// Compare even what is refused (the reasons become warnings).
    pub force: bool,
    /// Compare runs that rendered on different adapters.
    pub allow_other_adapters: bool,
}

pub struct Outcome {
    pub refused: bool,
    pub text: String,
    pub json: Json,
}

/// What of a summary the comparison needs.
struct Run {
    file: String,
    verdict: String,
    build: Option<String>,
    title: Option<String>,
    /// The input played (gate.ps1's `build input=` line: hashes of the
    /// recording and the script, or `none`).
    input: Option<String>,
    /// The adapter the run rendered on (the runtime's line, else the
    /// gate's pre-flight pick).
    adapter: Option<String>,
    settings: Option<BTreeMap<String, String>>,
    nominal: Option<f64>,
    play_s: f64,
    play_source: String,
    skip_s: Option<f64>,
    fps: Option<f64>,
    ms: Option<f64>,
}

impl Run {
    fn read(file: &str, j: &Json) -> Result<Run, String> {
        if j.get("schema").and_then(Json::str) != Some(SCHEMA) {
            return Err(format!("{file}: not a gate summary ({SCHEMA}); make one with victory gate-report --json"));
        }
        let s = |k: &[&str]| j.at(k).and_then(Json::str).map(str::to_owned);
        let n = |k: &[&str]| j.at(k).and_then(Json::num);
        let settings = match j.get("settings") {
            Some(Json::Obj(fields)) => Some(
                fields
                    .iter()
                    .filter(|(k, _)| !PER_RUN_SETTINGS.contains(&k.as_str()))
                    .map(|(k, v)| (k.clone(), v.str().unwrap_or("").to_owned()))
                    .collect(),
            ),
            _ => None,
        };
        Ok(Run {
            file: file.to_owned(),
            verdict: s(&["verdict"]).unwrap_or_default(),
            build: s(&["identity", "build", "victory_sha256"]),
            title: s(&["identity", "build", "title_sha256"]),
            input: s(&["identity", "build", "input"]),
            adapter: s(&["adapter", "name"]).or_else(|| s(&["adapter", "gate_pick"])),
            settings,
            nominal: n(&["identity", "nominal_seconds"]),
            play_s: n(&["gameplay", "seconds"]).unwrap_or(0.0),
            play_source: s(&["gameplay", "source"]).unwrap_or_default(),
            skip_s: n(&["thresholds", "skip_s"]),
            fps: n(&["fps", "median"]),
            ms: n(&["frame_ms", "median"]),
        })
    }
}

/// What two configurations differ in: `build`, then setting names.
fn differences(a: &Run, b: &Run) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if a.build != b.build {
        out.insert("build".to_owned());
    }
    if let (Some(x), Some(y)) = (&a.settings, &b.settings) {
        for k in x.keys().chain(y.keys()) {
            if x.get(k) != y.get(k) {
                out.insert(k.clone());
            }
        }
    }
    out
}

fn describe(a: &Run, b: &Run, keys: &BTreeSet<String>) -> String {
    keys.iter()
        .map(|k| {
            if k == "build" {
                let short = |r: &Run| r.build.as_deref().map_or("?".to_owned(), |h| h.chars().take(12).collect());
                format!("build {} -> {}", short(a), short(b))
            } else {
                let v = |r: &Run| r.settings.as_ref().and_then(|s| s.get(k)).map_or("(unset)".to_owned(), Clone::clone);
                format!("{k} {} -> {}", v(a), v(b))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Two-sided 95 % critical value of Student's t with `df` degrees of freedom.
pub fn t95(df: usize) -> f64 {
    const T: [f64; 30] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160, 2.145, 2.131, 2.120,
        2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056, 2.052, 2.048, 2.045, 2.042,
    ];
    match df {
        0 => f64::INFINITY,
        1..=30 => T[df - 1],
        31..=60 => 2.0,
        61..=120 => 1.98,
        _ => 1.96,
    }
}

/// Mean, standard error and 95 % interval of `d`.
fn mean_se(d: &[f64]) -> (f64, f64, f64, f64) {
    let n = d.len() as f64;
    let mean = d.iter().sum::<f64>() / n;
    if d.len() < 2 {
        return (mean, f64::NAN, f64::NAN, f64::NAN);
    }
    let var = d.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let se = (var / n).sqrt();
    let half = t95(d.len() - 1) * se;
    (mean, se, mean - half, mean + half)
}

pub fn compare(summaries: &[(String, Json)], o: &Options) -> Result<Outcome, String> {
    if summaries.len() < 2 || !summaries.len().is_multiple_of(2) {
        return Err(format!("give A/B pairs: a1 b1 [a2 b2 ...] ({} files given)", summaries.len()));
    }
    let runs = summaries.iter().map(|(f, j)| Run::read(f, j)).collect::<Result<Vec<_>, _>>()?;
    let (a_runs, b_runs): (Vec<&Run>, Vec<&Run>) = (runs.iter().step_by(2).collect(), runs.iter().skip(1).step_by(2).collect());
    let mut refusals = Vec::new();
    for r in &runs {
        match r.verdict.as_str() {
            "PASS" => {}
            "FAIL" if o.allow_fail => {}
            "FAIL" => refusals.push(format!("{} is a FAIL run (--allow-fail compares it)", r.file)),
            v => refusals.push(format!("{} is {v}: it cannot be judged, so it cannot be compared", r.file)),
        }
        if r.build.is_none() {
            refusals.push(format!("{}: the build is not recorded (not a gate.ps1 run)", r.file));
        }
        if r.settings.is_none() {
            refusals.push(format!("{}: the settings are not recorded (not a gate.ps1 run)", r.file));
        }
        if r.fps.is_none() || r.ms.is_none() {
            refusals.push(format!("{}: no frame statistics in gameplay", r.file));
        }
    }
    let same =|what: &str, f: &dyn Fn(&Run) -> String, refusals: &mut Vec<String>| {
        let values: BTreeSet<String> = runs.iter().map(f).collect();
        if values.len() > 1 {
            refusals.push(format!("the runs differ in {what}: {}", values.into_iter().collect::<Vec<_>>().join(" / ")));
        }
    };
    same("the title's executable", &|r| r.title.clone().unwrap_or("?".into()), &mut refusals);
    same("run length (gate -Seconds)", &|r| r.nominal.map_or("?".into(), |n| format!("{n} s")), &mut refusals);
    same("skip (--skip-s)", &|r| r.skip_s.map_or("?".into(), |n| format!("{n} s")), &mut refusals);
    same("how gameplay was found", &|r| r.play_source.clone(), &mut refusals);
    same("the input played (-InputPlay, -InputScript: by content)", &|r| r.input.clone().unwrap_or("not recorded".into()), &mut refusals);
    // Another card is another machine: its numbers say nothing of this one's.
    if !o.allow_other_adapters {
        same(
            "the adapter they rendered on (--allow-other-adapters compares them)",
            &|r| r.adapter.as_ref().map_or("not recorded".into(), |a| format!("\"{a}\"")),
            &mut refusals,
        );
    }
    // A frame cap measures another thing: compared only when it is what is meant to differ.
    let cap_intended = o.intended.as_deref().is_some_and(|i| i.split(',').any(|s| s.trim().eq_ignore_ascii_case(FRAME_CAP_SETTING)));
    if !cap_intended {
        let cap = |r: &Run| r.settings.as_ref().and_then(|s| s.get(FRAME_CAP_SETTING)).map_or("not recorded".into(), |v| format!("{FRAME_CAP_SETTING}={v}"));
        same("the frame cap (gate.ps1 -FrameCap; --intended VICTORY_FRAME_INTERVAL_MS to compare caps)", &cap, &mut refusals);
    }
    let mut plays: Vec<f64> = runs.iter().map(|r| r.play_s).collect();
    plays.sort_by(f64::total_cmp);
    let median_play = plays[plays.len() / 2];
    for r in &runs {
        if median_play > 0.0 && ((r.play_s - median_play) / median_play).abs() > MAX_PLAY_SPREAD {
            refusals.push(format!(
                "{}: {:.0} s in gameplay against a median of {:.0} s (more than {:.0}% off)",
                r.file,
                r.play_s,
                median_play,
                MAX_PLAY_SPREAD * 100.0
            ));
        }
    }
    // Every A alike, every B alike.
    for (side, group) in [("A", &a_runs), ("B", &b_runs)] {
        for r in group.iter().skip(1) {
            let d = differences(group[0], r);
            if !d.is_empty() {
                refusals.push(format!("the {side} runs differ among themselves: {} against {}: {}", group[0].file, r.file, describe(group[0], r, &d)));
            }
        }
    }
    let diff = differences(a_runs[0], b_runs[0]);
    let diff_text = if diff.is_empty() { "nothing (an A/A comparison: it measures the noise)".to_owned() } else { describe(a_runs[0], b_runs[0], &diff) };
    match &o.intended {
        Some(intended) => {
            let want: BTreeSet<String> = intended
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| if s.eq_ignore_ascii_case("build") { "build".to_owned() } else { s.to_ascii_uppercase() })
                .collect();
            if want != diff {
                refusals.push(format!("A and B differ in {diff_text}, not in what --intended names ({intended})"));
            }
        }
        None if diff.len() > 1 => {
            refusals.push(format!("A and B differ in more than one thing: {diff_text} (--intended names what is meant to differ)"))
        }
        None => {}
    }

    let mut text = String::new();
    let refused = !refusals.is_empty() && !o.force;
    if refused {
        let _ = writeln!(text, "REFUSED: these runs are not comparable");
        for r in &refusals {
            let _ = writeln!(text, "  {r}");
        }
        let json = Json::obj()
            .with("schema", "victory-gate-compare/1")
            .with("refused", true)
            .with("reasons", refusals.iter().map(|r| Json::from(r.as_str())).collect::<Vec<_>>());
        return Ok(Outcome { refused, text, json });
    }
    for r in &refusals {
        let _ = writeln!(text, "warning (--force): {r}");
    }
    let _ = writeln!(text, "A: {}  B: {}", a_runs[0].file, b_runs[0].file);
    let _ = writeln!(text, "B differs from A in: {diff_text}");
    let pairs = a_runs.len();
    let dfps: Vec<f64> = a_runs.iter().zip(&b_runs).map(|(a, b)| b.fps.unwrap_or(f64::NAN) - a.fps.unwrap_or(f64::NAN)).collect();
    let dms: Vec<f64> = a_runs.iter().zip(&b_runs).map(|(a, b)| b.ms.unwrap_or(f64::NAN) - a.ms.unwrap_or(f64::NAN)).collect();
    for (i, (a, b)) in a_runs.iter().zip(&b_runs).enumerate() {
        let _ = writeln!(
            text,
            "  pair {}: median fps {:.1} -> {:.1} ({:+.2}), median frame ms {:.1} -> {:.1} ({:+.2})",
            i + 1,
            a.fps.unwrap_or(f64::NAN),
            b.fps.unwrap_or(f64::NAN),
            dfps[i],
            a.ms.unwrap_or(f64::NAN),
            b.ms.unwrap_or(f64::NAN),
            dms[i]
        );
    }
    let mut json = Json::obj()
        .with("schema", "victory-gate-compare/1")
        .with("refused", false)
        .with("warnings", refusals.iter().map(|r| Json::from(r.as_str())).collect::<Vec<_>>())
        .with("difference", diff_text.as_str())
        .with("pairs", pairs);
    let mut winners = Vec::new();
    for (name, d, higher_better) in [("median fps", &dfps, true), ("median frame ms", &dms, false)] {
        let (mean, se, lo, hi) = mean_se(d);
        let winner = if pairs < 2 || !lo.is_finite() {
            None
        } else if lo > 0.0 {
            Some(if higher_better { "B" } else { "A" })
        } else if hi < 0.0 {
            Some(if higher_better { "A" } else { "B" })
        } else {
            None
        };
        if pairs >= 2 {
            let _ = writeln!(
                text,
                "{name}: B - A = {mean:+.2} ± {se:.2} (standard error, {pairs} pairs); 95% interval {lo:+.2} to {hi:+.2}: {}",
                match winner {
                    Some(w) => format!("{w} is better"),
                    None => "no winner (the interval includes zero)".to_owned(),
                }
            );
        } else {
            let _ = writeln!(text, "{name}: B - A = {mean:+.2}");
        }
        winners.push(winner);
        let key = if higher_better { "fps" } else { "frame_ms" };
        json = json.with(
            key,
            Json::obj()
                .with("mean_difference", mean)
                .with("standard_error", se)
                .with("ci95_low", lo)
                .with("ci95_high", hi)
                .with("winner", winner),
        );
    }
    if pairs < 2 {
        let _ = writeln!(text, "One pair proves nothing: runs of the same build differ by more than most changes. Run at least 3 A/B pairs (A B A B ...).");
    } else if winners[0].is_some() && winners[1].is_some() && winners[0] != winners[1] {
        let _ = writeln!(text, "fps and frame ms name different winners: look at the runs");
    }
    Ok(Outcome { refused, text, json })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(build: &str, rt: &str, fps: f64, play: f64) -> Json {
        Json::obj()
            .with("schema", SCHEMA)
            .with("verdict", "PASS")
            .with("thresholds", Json::obj().with("skip_s", 30.0))
            .with("gameplay", Json::obj().with("seconds", play).with("source", "play clock"))
            .with("fps", Json::obj().with("median", fps))
            .with("frame_ms", Json::obj().with("median", 1000.0 / fps))
            .with(
                "identity",
                Json::obj()
                    .with("nominal_seconds", 420.0)
                    .with("build", Json::obj().with("victory_sha256", build).with("title_sha256", "t1")),
            )
            .with(
                "settings",
                Json::obj()
                    .with("VICTORY_BVH_BUILDER", rt)
                    .with("VICTORY_FAST", "1")
                    .with("VICTORY_LOG_FILE", format!("C:\\out\\{fps}.log")),
            )
    }

    fn named(v: Vec<Json>) -> Vec<(String, Json)> {
        v.into_iter().enumerate().map(|(i, j)| (format!("{}{}.json", if i % 2 == 0 { "a" } else { "b" }, i / 2 + 1), j)).collect()
    }

    #[test]
    fn one_pair_proves_nothing() {
        let runs = named(vec![summary("x", "1", 25.0, 330.0), summary("y", "1", 27.0, 330.0)]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(!out.refused, "{}", out.text);
        assert!(out.text.contains("One pair proves nothing"), "{}", out.text);
        assert!(out.text.contains("build x -> y"), "{}", out.text);
        assert_eq!(out.json.at(&["fps", "winner"]), Some(&Json::Null));
    }

    #[test]
    fn several_pairs_name_a_winner_only_past_the_noise() {
        let clear: Vec<Json> =
            [(25.0, 27.0), (25.5, 27.2), (24.8, 26.9)].iter().flat_map(|&(a, b)| [summary("x", "1", a, 330.0), summary("x", "0", b, 330.0)]).collect();
        let out = compare(&named(clear), &Options::default()).unwrap();
        assert!(!out.refused, "{}", out.text);
        assert_eq!(out.json.at(&["fps", "winner"]).and_then(Json::str), Some("B"), "{}", out.text);
        assert_eq!(out.json.at(&["frame_ms", "winner"]).and_then(Json::str), Some("B"));
        let noisy: Vec<Json> =
            [(25.0, 27.0), (27.0, 25.0), (26.0, 26.5)].iter().flat_map(|&(a, b)| [summary("x", "1", a, 330.0), summary("x", "0", b, 330.0)]).collect();
        let out = compare(&named(noisy), &Options::default()).unwrap();
        assert_eq!(out.json.at(&["fps", "winner"]), Some(&Json::Null), "{}", out.text);
        assert!(out.text.contains("no winner"));
    }

    #[test]
    fn incomparable_runs_are_refused() {
        // Build and a setting both differ.
        let runs = named(vec![summary("x", "1", 25.0, 330.0), summary("y", "0", 27.0, 330.0)]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(out.refused);
        assert!(out.text.contains("more than one thing"), "{}", out.text);
        // ... unless both are intended.
        let o = Options { intended: Some("build,victory_bvh_builder".into()), ..Options::default() };
        assert!(!compare(&runs, &o).unwrap().refused);
        // Intended the wrong thing.
        let runs = named(vec![summary("x", "1", 25.0, 330.0), summary("x", "0", 27.0, 330.0)]);
        let o = Options { intended: Some("build".into()), ..Options::default() };
        assert!(compare(&runs, &o).unwrap().refused);
        // Durations too far apart; forced, a warning.
        let runs = named(vec![summary("x", "1", 25.0, 330.0), summary("y", "1", 27.0, 200.0)]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(out.refused && out.text.contains("in gameplay"), "{}", out.text);
        let out = compare(&runs, &Options { force: true, ..Options::default() }).unwrap();
        assert!(!out.refused && out.text.contains("warning (--force)"));
        // Not a gate run; an ERROR run; a FAIL run.
        let mut bare = summary("x", "1", 25.0, 330.0);
        if let Json::Obj(f) = &mut bare {
            f.retain(|(k, _)| k != "settings");
        }
        let out = compare(&named(vec![bare, summary("x", "1", 25.0, 330.0)]), &Options::default()).unwrap();
        assert!(out.text.contains("settings are not recorded"), "{}", out.text);
        let mut fail = summary("x", "1", 25.0, 330.0);
        if let Json::Obj(f) = &mut fail {
            f.retain(|(k, _)| k != "verdict");
            f.push(("verdict".into(), Json::from("FAIL")));
        }
        let runs = named(vec![fail, summary("y", "1", 25.0, 330.0)]);
        assert!(compare(&runs, &Options::default()).unwrap().refused);
        assert!(!compare(&runs, &Options { allow_fail: true, ..Options::default() }).unwrap().refused);
        // Per-run output paths are no difference; odd counts are an error.
        assert!(compare(&named(vec![summary("x", "1", 25.0, 330.0)]), &Options::default()).is_err());
    }

    /// `j` with `value` at `path` (objects on the way exist).
    fn set(mut j: Json, path: &[&str], value: &str) -> Json {
        let mut at = &mut j;
        for (i, key) in path.iter().enumerate() {
            let Json::Obj(fields) = at else { panic!("not an object at {key}") };
            if i + 1 == path.len() {
                fields.retain(|(k, _)| k != key);
                fields.push(((*key).to_owned(), Json::from(value)));
                return j;
            }
            at = &mut fields.iter_mut().find(|(k, _)| k == key).unwrap().1;
        }
        unreachable!()
    }

    #[test]
    fn caps_and_inputs_must_match() {
        let capped = |j: Json, cap: &str| set(j, &["settings", "VICTORY_FRAME_INTERVAL_MS"], cap);
        // The same build at 30 and at 60: refused, unless the cap is what is meant.
        let runs = named(vec![capped(summary("x", "1", 29.8, 330.0), "33.333"), capped(summary("x", "1", 45.0, 330.0), "16.667")]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(out.refused && out.text.contains("the frame cap"), "{}", out.text);
        let o = Options { intended: Some("VICTORY_FRAME_INTERVAL_MS".into()), ..Options::default() };
        assert!(!compare(&runs, &o).unwrap().refused);
        // A build change at one cap is fine.
        let runs = named(vec![capped(summary("x", "1", 29.8, 330.0), "33.333"), capped(summary("y", "1", 29.9, 330.0), "33.333")]);
        assert!(!compare(&runs, &Options::default()).unwrap().refused);
        // Another recording played: refused; the same one from another path: no difference.
        let input = |j: Json, hash: &str, path: &str| {
            set(set(j, &["identity", "build", "input"], hash), &["settings", "VICTORY_INPUT_PLAY"], path)
        };
        let runs = named(vec![
            input(summary("x", "1", 25.0, 330.0), "play:aaaa", "C:\\a\\r.txt"),
            input(summary("y", "1", 26.0, 330.0), "play:bbbb", "C:\\a\\r.txt"),
        ]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(out.refused && out.text.contains("the input played"), "{}", out.text);
        let runs = named(vec![
            input(summary("x", "1", 25.0, 330.0), "play:aaaa", "C:\\a\\r.txt"),
            input(summary("y", "1", 26.0, 330.0), "play:aaaa", "D:\\b\\copy.txt"),
        ]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(!out.refused, "{}", out.text);
        assert!(out.text.contains("B differs from A in: build x -> y\n"), "{}", out.text);
    }

    #[test]
    fn runs_on_other_adapters_are_refused() {
        let on = |j: Json, name: &str| set(j, &["adapter", "name"], name);
        let with_adapter = |j: Json| {
            let Json::Obj(mut f) = j else { unreachable!() };
            f.push(("adapter".into(), Json::obj()));
            Json::Obj(f)
        };
        let runs = named(vec![
            on(with_adapter(summary("x", "1", 25.0, 330.0)), "AMD Radeon RX 9070 XT"),
            on(with_adapter(summary("y", "1", 12.0, 330.0)), "AMD Radeon(TM) Graphics"),
        ]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(out.refused, "{}", out.text);
        assert!(out.text.contains("the adapter they rendered on"), "{}", out.text);
        assert!(out.text.contains("\"AMD Radeon RX 9070 XT\" / \"AMD Radeon(TM) Graphics\"") || out.text.contains("\"AMD Radeon(TM) Graphics\" / \"AMD Radeon RX 9070 XT\""), "{}", out.text);
        let o = Options { allow_other_adapters: true, ..Options::default() };
        assert!(!compare(&runs, &o).unwrap().refused);
        // The same adapter, one recorded by the runtime and one by the gate's pick only.
        let picked = set(with_adapter(summary("y", "1", 26.0, 330.0)), &["adapter", "gate_pick"], "AMD Radeon RX 9070 XT");
        let runs = named(vec![on(with_adapter(summary("x", "1", 25.0, 330.0)), "AMD Radeon RX 9070 XT"), picked]);
        assert!(!compare(&runs, &Options::default()).unwrap().refused);
        // Recorded for one run and not the other: refused too.
        let runs = named(vec![on(with_adapter(summary("x", "1", 25.0, 330.0)), "AMD Radeon RX 9070 XT"), summary("y", "1", 26.0, 330.0)]);
        let out = compare(&runs, &Options::default()).unwrap();
        assert!(out.refused && out.text.contains("not recorded"), "{}", out.text);
    }

    #[test]
    fn t_values() {
        assert_eq!(t95(1), 12.706);
        assert_eq!(t95(2), 4.303);
        assert_eq!(t95(500), 1.96);
        let (mean, se, lo, hi) = mean_se(&[1.0, 2.0, 3.0]);
        assert_eq!(mean, 2.0);
        assert!((se - (1.0f64 / 3.0).sqrt()).abs() < 1e-12);
        assert!(lo < 0.0 && hi > 4.0);
    }
}
