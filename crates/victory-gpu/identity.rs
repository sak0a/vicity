//! Conservative build-time adaptation of Kadir Ates's larpcity/larp#1875.
//! Hash Rust item spellings verbatim. Ignore ordinary trivia *between*
//! module items and omit only plain top-level test modules. This keeps
//! literals, macro input, doc attributes and token jointness intact.
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;

pub fn normalized(source: &str) -> Vec<u8> {
    let raw = || [b"raw\0".as_slice(), source.as_bytes()].concat();
    // Position-observing macros can see edits between items.
    if ["line", "column", "include", "track_caller"]
        .iter()
        .any(|name| {
            source
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == *name)
        })
    {
        return raw();
    }
    let Ok(file) = syn::parse_file(source) else {
        return raw();
    };
    if file.shebang.is_some() {
        return raw();
    }
    let mut out = b"items\0".to_vec();
    let mut end = 0;
    let mut append = |span: proc_macro2::Span, omit: bool| -> Option<()> {
        let range = span.byte_range();
        if range.is_empty() || range.start < end || !trivia(source.get(end..range.start)?) {
            return None;
        }
        let bytes = source.get(range.clone())?.as_bytes();
        end = range.end;
        if !omit {
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Some(())
    };
    for attr in &file.attrs {
        if append(attr.span(), false).is_none() {
            return raw();
        }
    }
    for item in &file.items {
        let test_module = matches!(item, syn::Item::Mod(m)
            if m.attrs.len() == 1 && m.attrs[0].path().is_ident("cfg")
            && m.attrs[0].parse_args::<syn::Ident>().is_ok_and(|arg| arg == "test"));
        if append(item.span(), test_module).is_none() {
            return raw();
        }
    }
    if !trivia(&source[end..]) {
        return raw();
    }
    out
}

// Never discard source on the strength of a span alone. Rust doc comments
// produce attribute tokens, ordinary comments and whitespace produce none.
fn trivia(gap: &str) -> bool {
    gap.parse::<proc_macro2::TokenStream>()
        .is_ok_and(|tokens| tokens.is_empty())
}

pub fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read translator source directory") {
        let path = entry.expect("read translator directory entry").path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}
