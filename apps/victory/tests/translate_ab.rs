//! Exercise the real CLI and process boundary with local synthetic inputs.
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

fn synthetic_pass() {
    for key in [
        "VICTORY_EMIT_DUMP",
        "VICTORY_LOG_FILE",
        "VICTORY_SHADER_CENSUS",
    ] {
        assert!(env::var_os(key).is_none(), "{key} reached child");
    }
    assert_eq!(
        env::var_os("VICTORY_DXIL").unwrap(),
        Path::new("validator.dll")
            .canonicalize()
            .unwrap()
            .into_os_string()
    );
    let args: Vec<_> = env::args().skip(2).collect();
    assert_eq!(args[0], "--host");
    assert_eq!(args[2..], ["--validate", "--time", "--", "synthetic input"]);
    let profile = &args[1];
    let hash = blake3::hash(b"synthetic");
    println!("AB1\theader\t{profile}\t{hash}");
    // A one-shot change models one executable producing different bytes of equal length.
    let digest = if fs::remove_file("one-changed-pass").is_ok() {
        blake3::hash(b"different")
    } else {
        hash
    };
    println!("AB1\trow\traw@0/0-Ps\tdxil 9 {digest}\t1\tvalid");
    println!("AB1\tend\t1");
    if Path::new("child-failure").exists() {
        std::process::exit(19);
    }
}

fn main() {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("translate-pass")) {
        return synthetic_pass();
    }
    let dir = tempfile::tempdir().unwrap();
    let victory = env!("CARGO_BIN_EXE_victory");
    let child = env::current_exe().unwrap();
    fs::write(dir.path().join("validator.dll"), b"fixture").unwrap();
    let mut compare = Command::new(victory);
    compare
        .args(["translate-ab", "synthetic input", "--baseline"])
        .arg(&child)
        .arg("--candidate")
        .arg(&child)
        .args(["--validate", "--time", "--expect-equal"])
        .env("VICTORY_DXIL", "validator.dll")
        .env("VICTORY_EMIT_DUMP", dir.path())
        .env("VICTORY_LOG_FILE", dir.path().join("parent.log"))
        .env("VICTORY_SHADER_CENSUS", "enabled");
    compare
        .current_dir(dir.path())
        .args(["--report", "comparison.txt"]);
    let output = compare.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report = dir.path().join("comparison.txt");
    let text = fs::read_to_string(&report).unwrap();
    assert!(text.contains(&format!("blake3 {}", blake3::hash(b"fixture"))));
    for host in ["wave32", "wave64"] {
        assert!(text.contains(&format!("{host} emitted 1 -> 1")));
    }
    assert_eq!(text.lines().last(), Some("complete: 0 differences"));
    assert!(!compare.output().unwrap().status.success());
    assert_eq!(fs::read_to_string(&report).unwrap(), text);
    fs::remove_file(&report).unwrap();
    fs::write(dir.path().join("one-changed-pass"), []).unwrap();
    let changed = compare.output().unwrap();
    assert!(!changed.status.success());
    let changed_report = fs::read_to_string(&report).unwrap();
    assert!(changed_report.contains("9 -> 9 bytes (+0)"));
    assert_eq!(
        changed_report.lines().last(),
        Some("complete: 1 differences")
    );
    fs::remove_file(&report).unwrap();
    fs::write(dir.path().join("child-failure"), []).unwrap();
    let failed = compare.output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("exited with"));
    assert!(!fs::read_to_string(&report).unwrap().contains("complete:"));

    // A parseable DXBC with zero parts gives matching failure rows in real passes.
    let mut empty_container = [0u8; 32];
    empty_container[..4].copy_from_slice(b"DXBC");
    empty_container[24] = 32;
    fs::write(dir.path().join("empty.dxbc"), empty_container).unwrap();
    let mut real = Command::new(victory);
    real.args([
        "translate-ab",
        "empty.dxbc",
        "--baseline",
        victory,
        "--expect-equal",
    ])
    .env_remove("VICTORY_VIEW_LIMIT");
    let failed = real
        .current_dir(dir.path())
        .args(["--report", "no-emission.txt"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("baseline emitted no DXIL"));
}
