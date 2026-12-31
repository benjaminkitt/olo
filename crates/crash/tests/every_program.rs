//! Every Olo program installs the crash report first thing: each file
//! with a program's `main` in apps/ and crates/ (not tests, benches,
//! examples or build scripts) calls `olo_crash::install()` before
//! anything else; but for the programs Rex puts on a far host, which run
//! there and not under Olo, whose reports would be written in a folder
//! nobody reads (`ON_A_HOST`).

use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for e in read.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if !matches!(name.as_str(), "target" | "tests" | "benches" | "examples" | "vendor" | "node_modules") && !name.starts_with('.') {
                walk(&p, out);
            }
        } else if name.ends_with(".rs") && name != "build.rs" {
            out.push(p);
        }
    }
}

/// Programs that run on a host Rex reaches, not under Olo: the typing
/// helper, Token Manager's own, and the DiskBackup host service there.
const ON_A_HOST: [&str; 3] = ["crates/rex-link/src/main.rs", "crates/pool/src/bin/olo-pool-host.rs", "crates/diskbackup/src/bin/olo-diskbackup-host.rs"];

/// Programs whose main does one thing that must come before anything is
/// set up, then installs the report before anything else.
///
/// Armada starts each run under `agent-init`. Older daemons call it
/// `sandbox-init` during an upgrade. The initializer must fork without
/// inheriting the crash handlers or the journal socket.
///
/// olo-session takes the pipe olo-login started it with
/// (`olo_system::fds::exec_failed`). It knows the pipe only by its number,
/// which could name another file once the program has opened one, and
/// `install` opens the journal's socket where stderr goes nowhere.
///
/// The OTalk worker must start before the desktop crash log opens.
///
/// Doctor's ARP hook runs as root under udev. Only the device event
/// dispatch and exit may precede the desktop crash reporter.
const INIT_FIRST: [(&str, &str); 4] = [
    (
        "apps/doctor/src/main.rs",
        r#"if let Some(code) = olo_doctor::network_arp::dispatch() {
               std::process::exit(code);
           }"#,
    ),
    (
        "apps/otalk/src/main.rs",
        r#"if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("sandbox-init")) {
               if otalk_sandbox::worker().is_err() {
                   std::process::exit(1);
               }
               return;
           }"#,
    ),
    (
        "apps/armadad/src/main.rs",
        r#"let mut raw_args = std::env::args_os().peekable();
           let argv0 = raw_args.next().unwrap_or_default();
           if matches!(raw_args.peek().and_then(|arg| arg.to_str()), Some("agent-init" | "sandbox-init")) {
               let Some(args) = olo_armadad::cli::text_arguments(raw_args) else { return std::process::ExitCode::from(2) };
               std::process::exit(olo_armada_pty::init::main(&args[1..]));
           }"#,
    ),
    ("crates/session/src/main.rs", "let failed = unsafe { olo_system::fds::exec_failed() };"),
];

/// Skip a block comment, including any comments nested inside it.
fn after_comment(mut text: &str) -> Option<&str> {
    let mut depth = 1;
    while depth > 0 {
        text = &text[text.find(['/', '*'])?..];
        if let Some(rest) = text.strip_prefix("*/") {
            depth -= 1;
            text = rest;
        } else if let Some(rest) = text.strip_prefix("/*") {
            depth += 1;
            text = rest;
        } else {
            text = &text[1..];
        }
    }
    Some(text)
}

/// Keep an entire literal together, even if it contains a program example.
fn literal_len(text: &str) -> Option<usize> {
    let start = text.strip_prefix(['b', 'c']).unwrap_or(text);
    if let Some(raw) = start.strip_prefix('r') {
        let quote = raw.find(|c| c != '#')?;
        let hashes = &raw[..quote];
        let body = raw[quote..].strip_prefix('"')?;
        let (end, _) = body.match_indices('"').find(|(at, _)| body[at + 1..].starts_with(hashes))?;
        return Some(text.len() - body.len() + end + 1 + hashes.len());
    }
    let mut chars = start.chars();
    let quote = chars.next()?;
    if quote == '\'' {
        // A lifetime has no closing quote. A character has one after
        // a single character or an escape.
        let mut look = chars.clone();
        if look.next()? != '\\' && look.next() != Some('\'') {
            return None;
        }
    } else if quote != '"' {
        return None;
    }
    while let Some(c) = chars.next() {
        if c == quote {
            return Some(text.len() - chars.as_str().len());
        }
        if c == '\\' {
            chars.next()?;
        }
    }
    None
}

/// Read words, literals and punctuation, skipping whitespace and comments.
fn tokens(mut text: &str) -> impl Iterator<Item = &str> + Clone {
    std::iter::from_fn(move || {
        loop {
            text = text.trim_start();
            if text.starts_with("//") {
                text = text.split_once('\n')?.1;
            } else if let Some(rest) = text.strip_prefix("/*") {
                text = after_comment(rest)?;
            } else {
                break;
            }
        }
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let first = text.chars().next()?;
        let len = match literal_len(text) {
            Some(len) => len,
            None if word(first) => text.find(|c| !word(c)).unwrap_or(text.len()),
            None => first.len_utf8(),
        };
        let (token, rest) = text.split_at(len);
        text = rest;
        Some(token)
    })
}

/// Check every top-level main, including versions selected by cfg.
/// Library helpers called main take arguments or live inside modules.
fn main_bodies(text: &str) -> impl Iterator<Item = impl Iterator<Item = &str>> {
    let mut stream = tokens(text);
    let mut depth = 0usize;
    std::iter::from_fn(move || {
        loop {
            match stream.next()? {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                "fn" if depth == 0 => {
                    let mut body = stream.clone();
                    if body.clone().take(2).eq(["r", "#"]) {
                        let _ = body.nth(1);
                    }
                    if !body.by_ref().take(3).eq(["main", "(", ")"]) {
                        continue;
                    }
                    // An array length in the return type has its own semicolon.
                    let mut nested = 0usize;
                    for token in body.by_ref() {
                        match token {
                            "{" if nested == 0 => return Some(body),
                            ";" if nested == 0 => break,
                            "(" | "[" | "{" => nested += 1,
                            ")" | "]" | "}" => nested = nested.saturating_sub(1),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    })
}

fn installs_first<'a>(mut body: impl Iterator<Item = &'a str>, init: &str) -> bool {
    tokens(init).chain(tokens("olo_crash::install();")).all(|expected| body.next() == Some(expected))
}

#[test]
fn every_program_installs_it_first() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    walk(&root.join("apps"), &mut files);
    walk(&root.join("crates"), &mut files);
    let mut mains = 0;
    let mut missing = Vec::new();
    let mut unseen = std::collections::BTreeMap::from(INIT_FIRST);
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        if !text.contains("main") {
            continue;
        }
        let mut bodies = main_bodies(&text).peekable();
        if bodies.peek().is_none() {
            continue;
        }
        mains += 1;
        let rel = f.strip_prefix(&root).unwrap_or(&f).display().to_string();
        if ON_A_HOST.contains(&rel.as_str()) {
            continue;
        }
        let init = unseen.remove(rel.as_str()).unwrap_or_default();
        if bodies.any(|body| !installs_first(body, init)) {
            missing.push(rel);
        }
    }
    assert!(mains >= 49, "only {mains} programs found: the walk is wrong");
    assert!(unseen.is_empty(), "did not check main in {:?}", unseen.keys());
    assert!(missing.is_empty(), "these programs' main doesn't start with olo_crash::install(): {missing:?}");
}

#[test]
fn comments_and_literals_cannot_stand_in_for_main() {
    for (open, close) in [
        ("/*", "*/"),
        ("/* /* nested */", "*/"),
        ("const S: &str = \"", "\";"),
        ("const S: &str = \"escaped \\\"", "\";"),
        ("const B: &[u8] = b\"", "\";"),
        ("const R: &str = r##\"one \"#", "\"##;"),
        ("const B: &[u8] = br#\"one \"", "\"#;"),
        ("const C: &std::ffi::CStr = cr#\"one \"", "\"#;"),
    ] {
        let example = format!("{open}\nfn main() {{ olo_crash::install(); }}\n{close}\n");
        assert!(main_bodies(&example).next().is_none(), "{open}");
        let text = format!("{example}const QUOTE: char = '\"';\nfn main() {{ run(); }}");
        assert!(!installs_first(main_bodies(&text).next().unwrap(), ""), "{open}");
    }
}

#[test]
fn each_cfg_variant_has_to_install_the_report() {
    for init in std::iter::once("").chain(INIT_FIRST.map(|(_, init)| init)) {
        let check = |first: &str, second: &str| {
            let text = format!("#[cfg(unix)]\nfn main() {{ {first} }}\n#[cfg(not(unix))]\npub fn r#main() {{ {second} }}");
            main_bodies(&text).map(|body| installs_first(body, init)).collect::<Vec<_>>()
        };
        let good = format!("{init} olo_crash::install();");
        assert_eq!(check(&good, &good), [true, true]);
        assert_eq!(check(&good, "run();"), [true, false]);
        assert_eq!(check("run();", &good), [false, true]);
    }
}

#[test]
fn the_first_statement_can_share_a_line_with_the_brace() {
    for header in ["fn main()", "pub fn main() -> std::process::ExitCode", "fn main() -> Result<(), [u8; 4]>"] {
        let check = |body: &str| installs_first(main_bodies(&format!("{header} {{ {body} }}")).next().unwrap(), "");
        assert!(check("olo_crash::install(); run();"));
        assert!(check("/* before */ olo_crash::install(); // first\n run();"));
        assert!(!check("run();\n olo_crash::install();"));
        assert!(!check("/* olo_crash::install(); */ run();"));
    }
    assert!(main_bodies("pub fn main(args: &[String]) -> i32 { 0 }").next().is_none());
    assert!(main_bodies("mod test {\n    fn main() {}\n}").next().is_none());
}

#[test]
fn only_the_allowed_startup_code_can_precede_install() {
    for (_, init) in INIT_FIRST {
        let check = |body: &str| installs_first(main_bodies(&format!("pub fn main() {{ {body} }}")).next().unwrap(), init);
        assert!(check(&format!("/* tracing /* nested */ */ {init} // set_var\nolo_crash::install(); /* done */")));
        assert!(!check(&format!("olo_crash::install(); {init}")));
        assert!(!check(&format!("extra();\n{init}\nolo_crash::install();")));
        assert!(!check(&format!("{init}\nextra(); olo_crash::install();")));
        assert!(!check(&format!("{init}\n}}\nfn later() {{ olo_crash::install();")));
    }
}
