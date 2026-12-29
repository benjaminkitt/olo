//! Generate dispatch keys from the compiler's tables and icon names
//! from the standalone list and the desktop drawings.

use std::{env, fmt::Write, fs, path::PathBuf};

macro_rules! icons {
    ($($name:literal),+ $(,)?) => {
        const STANDALONE: &[&str] = &[$($name),+];
    };
}
include!("src/standalone_icons.rs");

fn icon_names() -> String {
    // A copy of the language crate can build without the desktop artwork.
    let directory = PathBuf::from("../../data/icons/svg");
    let mut extra = Vec::new();
    if directory.try_exists().unwrap() {
        println!("cargo:rerun-if-changed={}", directory.display());
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file()
                && let Some(name) = entry.file_name().to_str().and_then(|s| s.strip_suffix(".svg"))
                && !STANDALONE.contains(&name)
            {
                extra.push(name.to_owned());
            }
        }
        extra.sort_unstable();
    }
    format!("pub const STANDALONE: &[&str] = &{STANDALONE:?};\npub const DESKTOP_EXTRA: &[&str] = &{extra:?};\n")
}

fn variant(name: &str) -> String {
    let mut out = String::new();
    for word in name.split(['.', '_']) {
        assert!(!word.is_empty() && word.bytes().all(|c| c.is_ascii_alphanumeric()), "Invalid registry name {name}");
        out.push(word.as_bytes()[0].to_ascii_uppercase() as char);
        out.push_str(&word[1..]);
    }
    out
}

fn main() {
    println!("cargo:rerun-if-changed=src/elements.txt");
    println!("cargo:rerun-if-changed=src/library.txt");
    println!("cargo:rerun-if-changed=src/document_parts.txt");
    // Table edits rerun this generator. Only the language library
    // needs to embed the tables in its binary.
    let elements = fs::read_to_string("src/elements.txt").expect("read src/elements.txt");
    let elements = elements.split_once("# elements\n").expect("control section").1;
    let parts = fs::read_to_string("src/document_parts.txt").expect("read src/document_parts.txt");
    let library = fs::read_to_string("src/library.txt").expect("read src/library.txt");
    let mut out = String::from("dispatch!(Control, Element, element, elements;\n");
    for (i, row) in elements.lines().chain(parts.lines()).filter(|l| !l.is_empty()).enumerate() {
        let name = row.split_once('(').expect("control signature").0;
        writeln!(out, "    {} = {i} => {name:?},", variant(name)).unwrap();
    }
    out.push_str(");\ndispatch!(CheckOperation, Entry, entry, entries;\n");
    for (i, row) in library.lines().filter(|l| !l.is_empty() && !l.starts_with("# ")).enumerate() {
        if let Some(check) = row.strip_prefix("check ") {
            let name = check.split_once('(').expect("check signature").0;
            writeln!(out, "    {} = {i} => {name:?},", variant(name)).unwrap();
        }
    }
    out.push_str(");\n");
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(dir.join("bindings.rs"), out).unwrap();
    fs::write(dir.join("icon_names.rs"), icon_names()).unwrap();
}
