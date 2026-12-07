#![cfg(windows)]

use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::process::Command;

#[test]
fn held_stamp_stops_shaders_before_progress_walk() {
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("cache");
    let shaders = cache.join("shaders");
    let input = root.path().join("input");
    fs::create_dir_all(&shaders).unwrap();
    fs::create_dir(&input).unwrap();
    let stamp = shaders.join("last-build.txt");
    fs::write(&stamp, "current 99\n").unwrap();
    let _reader = fs::OpenOptions::new().read(true).share_mode(1).open(&stamp).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_victory"))
        .current_dir(root.path())
        .env_remove("VICTORY_CONFIG")
        .env_remove("VICTORY_AUDIO_CAPTURE")
        .env("VICTORY_CACHE_DIR", &cache)
        .env("VICTORY_DATA_DIR", root.path().join("data"))
        .args(["shaders", "--progress"])
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalidating last-build.txt"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PROGRESS shaders"));
    assert_eq!(fs::read_to_string(&stamp).unwrap(), "current 99\n");
}
