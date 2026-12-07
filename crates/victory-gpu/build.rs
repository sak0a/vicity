//! Fingerprint inputs to translation and cache encoding.
mod identity;

use std::path::Path;

fn field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn main() {
    let root = Path::new("../..");
    let source = Path::new("crates/victory-shader/src");
    println!("cargo:rerun-if-changed={}", root.join(source).display());
    let mut all: Vec<_> = [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "crates/victory-shader/build.rs",
        "crates/victory-shader/Cargo.toml",
        "crates/victory-gpu/Cargo.toml",
        "crates/victory-gpu/build.rs",
        "crates/victory-gpu/identity.rs",
        "crates/victory-gpu/src/shader_cache.rs",
    ]
    .map(|p| root.join(p))
    .into();
    identity::files(&root.join(source), &mut all);
    all.sort();
    let mut hash = blake3::Hasher::new();
    field(&mut hash, b"vicity translator source v2");
    for path in all {
        println!("cargo:rerun-if-changed={}", path.display());
        let name = path
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        field(&mut hash, name.as_bytes());
        let bytes = std::fs::read(&path).expect("read translator identity input");
        if path.extension().is_some_and(|ext| ext == "rs")
            && (path.starts_with(root.join(source)) || name.ends_with("/shader_cache.rs"))
        {
            field(
                &mut hash,
                &identity::normalized(std::str::from_utf8(&bytes).unwrap()),
            );
        } else {
            field(&mut hash, &bytes);
        }
    }
    let compiler = std::process::Command::new(std::env::var_os("RUSTC").expect("Cargo compiler"))
        .arg("-vV")
        .output()
        .expect("identify compiler");
    assert!(compiler.status.success(), "identify compiler");
    field(&mut hash, &compiler.stdout);
    for name in [
        "TARGET",
        "CARGO_ENCODED_RUSTFLAGS",
        "PROFILE",
        "OPT_LEVEL",
        "DEBUG",
    ] {
        field(
            &mut hash,
            std::env::var_os(name)
                .unwrap_or_default()
                .as_encoded_bytes(),
        );
    }
    println!(
        "cargo:rustc-env=VICTORY_TRANSLATOR={}",
        hash.finalize().to_hex()
    );
}
