use std::{fs, process::Command};

#[test]
fn gate_report_preserves_input_even_when_it_is_the_runtime_log() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("victory.log");
    let mut log = String::new();
    for second in [1, 6, 11] {
        log.push_str(&format!("2030-01-01T00:00:{second:02}Z INFO victory_gpu::host: 40.0 fps, 25.0 ms/frame (2.0 preparing; 3.0 on the GPU), 3000 draws/frame\r\n"));
    }
    log.push_str("2030-01-01T00:00:12Z INFO gate.ps1: stop requested at 12 s\r\n");
    fs::write(&input, &log).unwrap();
    victory_core::ensure_outside_repo(&input).unwrap();

    // Equality passes for this short run.
    // Invalid numeric floors reach validation; malformed text is rejected by clap.
    for (floor, code) in [
        ("40", 0),
        ("NaN", 1),
        ("inf", 1),
        ("-1", 1),
        ("0", 1),
        ("oops", 2),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_victory"))
            .arg("gate-report")
            .arg(&input)
            .arg("--min-play-s=0")
            .arg(format!("--min-p5-fps={floor}"))
            .env("VICTORY_LOG_FILE", &input)
            .output()
            .unwrap();
        assert_eq!(fs::read(&input).unwrap(), log.as_bytes(), "{floor}");
        assert_eq!(output.status.code(), Some(code), "{floor}");
    }
}
