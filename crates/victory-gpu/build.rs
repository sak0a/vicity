//! Source-mode identity and the diagnostic stamp stored in each translation.
mod identity;

use std::collections::BTreeSet;
use std::path::Path;

fn field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn manifest(path: &str) -> toml::Value {
    println!("cargo:rerun-if-changed={path}");
    std::fs::read_to_string(path).unwrap().parse().unwrap()
}

fn dependencies(hash: &mut blake3::Hasher) {
    // Limit resolved versions and checksums to the translator's closure.
    let lock = manifest("../../Cargo.lock");
    let packages = lock["package"].as_array().unwrap();
    let mut pending = vec!["victory-shader"];
    let mut selected = BTreeSet::new();
    while let Some(spec) = pending.pop() {
        let mut words = spec.split_whitespace();
        let name = words.next().unwrap();
        let version = words.next();
        let package = packages
            .iter()
            .find(|p| {
                p["name"].as_str() == Some(name)
                    && version.is_none_or(|v| p["version"].as_str() == Some(v))
            })
            .expect("locked translator dependency");
        if !selected.insert(package.to_string()) {
            continue;
        }
        if let Some(deps) = package.get("dependencies") {
            pending.extend(deps.as_array().unwrap().iter().map(|d| d.as_str().unwrap()));
        }
    }
    for package in selected {
        field(hash, package.as_bytes());
    }
    let workspace = manifest("../../Cargo.toml");
    // All inherited dependency declarations used by the shader manifest,
    // including target-specific sections and their enabled features.
    fn inherited(value: &toml::Value, workspace: &toml::Value, hash: &mut blake3::Hasher) {
        if let Some(table) = value.as_table() {
            for (key, child) in table {
                if child.get("workspace").and_then(toml::Value::as_bool) == Some(true)
                    && let Some(dep) = workspace["workspace"]["dependencies"].get(key.as_str())
                {
                    field(hash, dep.to_string().as_bytes());
                }
                inherited(child, workspace, hash);
            }
        }
    }
    inherited(&manifest("../victory-shader/Cargo.toml"), &workspace, hash);
}

fn main() {
    let source = Path::new("../victory-shader/src");
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=identity.rs");
    let mut all = vec![
        Path::new("../victory-shader/Cargo.toml").to_owned(),
        Path::new("../victory-shader/build.rs").to_owned(),
        Path::new("../../rust-toolchain.toml").to_owned(),
        Path::new("src/shader_cache.rs").to_owned(),
    ];
    identity::files(source, &mut all);
    all.sort();
    let mut hash = blake3::Hasher::new();
    dependencies(&mut hash);
    for path in all {
        println!("cargo:rerun-if-changed={}", path.display());
        let bytes = std::fs::read(&path).expect("read translator input");
        let body = match path.extension().and_then(|e| e.to_str()) {
            Some("rs") => {
                let text = std::str::from_utf8(&bytes).unwrap();
                // These files guard their entire contents, independently of
                // their names and of the cfg on their parent module.
                if text.lines().next() == Some("#![cfg(test)]") {
                    continue;
                }
                identity::normalized(text)
            }
            Some("toml") => std::str::from_utf8(&bytes)
                .unwrap()
                .replace("\r\n", "\n")
                .into_bytes(),
            _ => bytes,
        };
        field(
            &mut hash,
            path.to_str().unwrap().replace('\\', "/").as_bytes(),
        );
        field(&mut hash, &body);
    }
    println!(
        "cargo:rustc-env=VICTORY_TRANSLATOR={}",
        hash.finalize().to_hex()
    );
}
