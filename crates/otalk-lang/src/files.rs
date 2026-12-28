//! Multi-file apps sharing one flat namespace with no imports. `app.otalk` opens `app Name { ... }`,
//! and extra files hold top-level members (`state`, `fn`, `view`) directly. Apps split along spec
//! groups (for example, "Going around" lives in `going-around.otalk` and `going-around.checks.otalk`).
//!
//! For storage, diffing, merging, and sharing, all files concatenate into one text separated by
//! `//// filename.otalk` markers, which the compiler treats as ordinary comments.

use std::fmt::Write as _;
use std::ops::Range;

/// Default entry filenames for an app (`app.otalk`) and its checks (`checks.otalk`).
pub const APP: &str = "app.otalk";
pub const CHECKS: &str = "checks.otalk";
const MARK: &str = "//// ";
const MORE_CHECKS: &str = ".checks.otalk";
/// Recommended max lines per `.otalk` file when splitting an app into modules.
pub const LONG: usize = 600;

/// Single virtual file slice and its byte offset inside the concatenated source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece<'a> {
    pub name: &'a str,
    pub text: &'a str,
    pub from: usize,
}

impl Piece<'_> {
    pub fn lines(&self) -> usize {
        self.text.lines().count()
    }
}

/// Validates an extra app filename (other than `app.otalk` and `checks.otalk`).
pub fn is_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(MORE_CHECKS).or(name.strip_suffix(".otalk")) else { return false };
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    !stem.is_empty() && stem.len() <= 60 && stem.chars().all(plain) && !matches!(stem, "app" | "checks")
}

pub fn is_checks(name: &str) -> bool {
    name == CHECKS || name.ends_with(MORE_CHECKS)
}

/// Converts a spec group heading into its matching `.otalk` or `.checks.otalk` filename.
pub fn for_group(group: &str, checks: bool) -> String {
    let mut stem = String::new();
    for c in group.to_lowercase().chars() {
        let plain = match c {
            'ä' | 'á' | 'à' | 'â' | 'å' | 'ã' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ö' | 'ó' | 'ò' | 'ô' | 'õ' | 'ø' => 'o',
            'ü' | 'ú' | 'ù' | 'û' => 'u',
            'ç' => 'c',
            'ß' => 's',
            'ñ' => 'n',
            c if c.is_ascii_alphanumeric() => c,
            _ => '-',
        };
        if plain != '-' || !stem.is_empty() && !stem.ends_with('-') {
            stem.push(plain);
        }
    }
    let stem = stem.trim_end_matches('-').chars().take(60).collect::<String>();
    let stem = if stem.is_empty() || matches!(&*stem, "app" | "checks") { format!("{stem}-part") } else { stem };
    format!("{}{}", stem.trim_start_matches('-'), if checks { MORE_CHECKS } else { ".otalk" })
}

/// Splits concatenated source into virtual files, naming the first slice `main`.
pub fn split<'a>(code: &'a str, main: &'a str) -> Vec<Piece<'a>> {
    let mut out: Vec<Piece<'a>> = Vec::new();
    let (mut name, mut from, mut at) = (main, 0, 0);
    for l in code.split_inclusive('\n') {
        if let Some(next) = l.strip_prefix(MARK).map(str::trim).filter(|n| is_name(n)) {
            out.push(Piece { name, text: &code[from..at], from });
            (name, from) = (next, at + l.len());
        }
        at += l.len();
    }
    out.push(Piece { name, text: &code[from..], from });
    out
}

/// Concatenates virtual files with `////` headers, omitting empty files other than the first.
pub fn join<N: AsRef<str>, T: AsRef<str>>(files: &[(N, T)]) -> String {
    let mut out = String::new();
    for (i, (name, text)) in files.iter().enumerate() {
        let text = text.as_ref();
        if i == 0 {
            out.push_str(text);
            continue;
        }
        if text.trim().is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let _ = writeln!(out, "{MARK}{}", name.as_ref());
        out.push_str(text);
    }
    out
}

/// Returns the contents of a single virtual file by name.
pub fn get<'a>(code: &'a str, main: &'a str, name: &str) -> Option<&'a str> {
    split(code, main).into_iter().find(|p| p.name == name).map(|p| p.text)
}

/// Replaces, appends, or removes (when `text` is empty) one virtual file in concatenated source.
pub fn put(code: &str, main: &str, name: &str, text: &str) -> String {
    let mut all: Vec<(String, String)> = split(code, main).iter().map(|p| (p.name.to_string(), p.text.to_string())).collect();
    match all.iter_mut().find(|(n, _)| n == name) {
        Some((_, t)) => *t = text.into(),
        None => all.push((name.into(), text.into())),
    }
    join(&all)
}

/// Maps a byte offset in concatenated source to its virtual file and 1-based line number.
pub fn place<'a>(code: &'a str, main: &'a str, at: usize) -> (Piece<'a>, usize) {
    let p = split(code, main).into_iter().rev().find(|p| p.from <= at).expect("the first one begins at 0");
    let inside = (at - p.from).min(p.text.len());
    (p, p.text.as_bytes()[..inside].iter().filter(|b| **b == b'\n').count() + 1)
}

/// Byte range covering all extra code files after `app.otalk`, where top-level members are allowed.
pub fn beside(code: &str) -> Range<usize> {
    let all = split(code, APP);
    let from = all.iter().skip(1).find(|p| !is_checks(p.name)).map_or(usize::MAX, |p| p.from);
    from..code.len()
}

/// Reads all `.otalk` code and `.checks.otalk` files from an app folder (`None` if `app.otalk` is
/// missing).
pub fn read(folder: &std::path::Path) -> Option<(String, String)> {
    let (mut code, mut checks) = (vec![(APP.to_string(), String::new())], vec![(CHECKS.to_string(), String::new())]);
    let mut paths: Vec<_> = std::fs::read_dir(folder).ok()?.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths.iter().filter(|p| p.extension().is_some_and(|e| e == "otalk")) {
        let name = p.file_name()?.to_string_lossy().to_string();
        if (!is_name(&name) && name != APP && name != CHECKS) || !p.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let text = std::fs::read_to_string(p).ok()?;
        if split(&text, &name).len() != 1 {
            return None;
        }
        let all = if is_checks(&name) { &mut checks } else { &mut code };
        if name == all[0].0 { all[0].1 = text } else { all.push((name, text)) }
    }
    (!code[0].1.is_empty()).then(|| (join(&code), join(&checks)))
}

/// Join app modules and check modules at the boundary recorded in `Program.ends`.
pub fn joined(app: &str, checks: &str) -> String {
    if checks.is_empty() { app.to_owned() } else { format!("{app}\n{checks}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_put_together_and_taken_apart() {
        let all = [(APP, "app A {\n}\n"), ("cells.otalk", "fn a() -> Int { 1 }"), ("going-around.otalk", "state x = 1\n")];
        let code = join(&all);
        assert_eq!(code, "app A {\n}\n//// cells.otalk\nfn a() -> Int { 1 }\n//// going-around.otalk\nstate x = 1\n");
        let back: Vec<(&str, &str)> = split(&code, APP).iter().map(|p| (p.name, p.text)).collect();
        assert_eq!(back[2], all[2]);
        assert_eq!(join(&back), code, "it stays the same from then on");
        assert_eq!(place(&code, APP, code.find("x = 1").unwrap()).1, 1);
        assert_eq!(place(&code, APP, code.find("fn a").unwrap()).0.name, "cells.otalk");
        assert_eq!(get(&code, APP, "cells.otalk"), Some("fn a() -> Int { 1 }\n"));
        assert_eq!(split(&put(&code, APP, "cells.otalk", ""), APP).len(), 2);
        assert_eq!(split(&put(&code, APP, "new.otalk", "let a = 1"), APP)[3].text, "let a = 1");
        // One file is just that.
        assert_eq!(split("app A { }", APP), [Piece { name: APP, text: "app A { }", from: 0 }]);
        // Ignore ordinary `////` comments that are not valid extra `.otalk` filenames.
        assert_eq!(split("//// Cells\n//// ../x.otalk\n//// app.otalk\n", APP).len(), 1);
    }

    #[test]
    fn a_group_has_a_file() {
        assert_eq!(for_group("Going around", false), "going-around.otalk");
        assert_eq!(for_group("Größe & Farbe!", true), "grose-farbe.checks.otalk");
        assert_eq!(for_group("App", false), "app-part.otalk");
        for g in ["Going around", "Größe & Farbe!", "App", "Tables", "2 players"] {
            assert!(is_name(&for_group(g, false)) && is_name(&for_group(g, true)), "{g}");
        }
        for bad in ["../a.otalk", "A.otalk", "a", ".otalk", "app.otalk", "checks.otalk", "a/b.otalk", "app.checks.otalk"] {
            assert!(!is_name(bad), "{bad}");
        }
    }
}
