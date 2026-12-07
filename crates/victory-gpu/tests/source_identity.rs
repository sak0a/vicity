#[path = "../identity.rs"]
mod identity;

use identity::normalized;

#[test]
fn ignores_inter_item_trivia_and_unconditional_test_module() {
    let plain = "fn one() {}\nfn two() {}";
    assert_eq!(
        normalized(plain),
        normalized("fn one() {} // comment\n#[cfg(test)] mod tests { fn x() {} }\nfn two() {}"),
    );
}

#[test]
fn ambiguous_cfg_literals_and_macro_tokens_keep_their_spelling() {
    for (a, b) in [
        (
            "#[cfg(any(test, windows))] mod m {}",
            "#[cfg(test)] mod m {}",
        ),
        (
            "const S: &str = r#\"// one\"#;",
            "const S: &str = r#\"// two\"#;",
        ),
        ("m!(a && b);", "m!(a & & b);"),
        ("const N:u32=line!();", "\nconst N:u32=line!();"),
        ("/// first\nfn f() {}", "/// second\nfn f() {}"),
    ] {
        assert_ne!(normalized(a), normalized(b));
    }
}

#[test]
fn nested_new_sources_and_non_rust_inputs_are_discovered() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("emit/new");
    std::fs::create_dir_all(&nested).unwrap();
    let inputs = [nested.join("table.bin"), nested.join("translate.rs")];
    for path in &inputs {
        std::fs::write(path, b"synthetic").unwrap();
    }
    let mut found = Vec::new();
    identity::files(dir.path(), &mut found);
    found.sort();
    assert_eq!(found, inputs);
}
