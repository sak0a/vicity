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

#[test]
fn position_words_and_stringification() {
    let source = "fn f(column: usize) { let line = stringify!(column + 1); }";
    assert_eq!(
        normalized(source),
        normalized(&format!("// include a line\n{source}"))
    );
    assert_ne!(normalized(source), normalized(&source.replace("+ 1", "+1")));
    for sensitive in [
        "fn f() { let _ = std::column!(); }",
        "#[track_caller] fn f() {}",
    ] {
        assert_ne!(normalized(sensitive), normalized(&format!("\n{sensitive}")));
    }
}

#[test]
fn repository_sources_have_checkout_independent_identities() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("src/shader_cache.rs")];
    identity::files(&root.join("../victory-shader/src"), &mut files);
    for file in files
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
    {
        let lf = std::fs::read_to_string(file).unwrap().replace("\r\n", "\n");
        let digest = normalized(&lf);
        assert_eq!(
            digest,
            normalized(&lf.replace('\n', "\r\n")),
            "{}",
            file.display()
        );
        if file.ends_with("lower.rs") || file.ends_with("shader_cache.rs") {
            assert!(digest.starts_with(b"items\0"), "{}", file.display());
            assert_eq!(digest, normalized(&format!("// ordinary comment\n{lf}")));
        }
    }
}

/// Every new literal switch needs an output/host/diagnostic classification.
/// This inventory only exercises source coverage. Its values never enter a key.
#[test]
fn classify_new_translator_settings() {
    let cache = include_str!("../src/shader_cache.rs");
    let table = cache
        .split_once("fn emitter_switches")
        .unwrap()
        .1
        .split_once("/// What identifies")
        .unwrap()
        .0;
    let separately_keyed_or_ignored = [
        "VICTORY_BVH_BUILDER",
        "VICTORY_BVH_LOOP_LIMIT",
        "VICTORY_BVH_MISS",
        "VICTORY_BVH_PAGE_REUSE",
        "VICTORY_CONSOLE_DXC",
        "VICTORY_D3D12_ADAPTER",
        "VICTORY_D3D12_DEBUG",
        "VICTORY_DESC_WHY",
        "VICTORY_DIFF_ONLY",
        "VICTORY_DXIL",
        "VICTORY_EMIT_DUMP",
        "VICTORY_GROUP_SYNC",
        "VICTORY_HW_RT",
        "VICTORY_HW_RT_DUMP",
        "VICTORY_HW_RT_HEAP",
        "VICTORY_HW_RT_LIFT",
        "VICTORY_HW_RT_PROCEED_LIMIT",
        "VICTORY_HW_RT_PROGRAMS",
        "VICTORY_HW_RT_WHY",
        "VICTORY_ISA_ALL",
        "VICTORY_ISA_ONLY",
        "VICTORY_KNOWN_SHADERS",
        "VICTORY_LEGACY_MUL",
        "VICTORY_PC_DXC",
        "VICTORY_PORT_CBV",
        "VICTORY_PROBE",
        "VICTORY_RDNA_FLOAT",
        "VICTORY_REF_PS",
        "VICTORY_REF_VS",
        "VICTORY_SHADER_CENSUS",
        "VICTORY_SHADER_LOOP_LIMIT",
        "VICTORY_SHADER_OPT",
        "VICTORY_SHADER_SOURCE_HASH",
        "VICTORY_SHADER_SWITCHES",
        "VICTORY_TEST_OPS",
        "VICTORY_WARP",
        "VICTORY_WAVE_DUMP",
        "VICTORY_WAVE_WHY",
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../victory-shader/src");
    let mut files = Vec::new();
    identity::files(&root, &mut files);
    for file in files
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
    {
        let source = std::fs::read_to_string(file).unwrap();
        for tail in source.split("\"VICTORY_").skip(1) {
            let suffix = tail
                .split(|c: char| !c.is_ascii_uppercase() && !c.is_ascii_digit() && c != '_')
                .next()
                .unwrap();
            if tail[suffix.len()..].starts_with('"') {
                let name = format!("VICTORY_{suffix}");
                assert!(
                    table.contains(&format!("\"{name}\""))
                        || separately_keyed_or_ignored.contains(&name.as_str()),
                    "classify {name} in {}",
                    file.display()
                );
            }
        }
    }
}
