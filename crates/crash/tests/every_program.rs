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

/// Programs whose main first hands one mode to code that must start with
/// nothing set up, then installs the report before anything else for
/// every other: Agent Armada's daemon is also each sandbox's first
/// process (`sandbox-init`, the init of the sandbox's own process
/// namespace), which forks before any thread, and which the report's
/// handlers would open to an agent's `kill -ABRT 1` and its journal
/// to the host's.
const INIT_FIRST: [&str; 1] = ["apps/armadad/src/main.rs"];

#[test]
fn every_program_installs_it_first() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    walk(&root.join("apps"), &mut files);
    walk(&root.join("crates"), &mut files);
    let mut mains = 0;
    let mut missing = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        // A program's main: at the start of a line, not in a test module.
        let Some(at) = text.lines().position(|l| l.starts_with("fn main()")) else { continue };
        mains += 1;
        let first = text.lines().skip(at + 1).map(str::trim).find(|l| !l.is_empty());
        let rel = f.strip_prefix(&root).unwrap_or(&f).display().to_string();
        if ON_A_HOST.contains(&rel.as_str()) {
            continue;
        }
        if INIT_FIRST.contains(&rel.as_str()) {
            // (The hand-off, then the report, in this main: nothing else first.)
            let body: Vec<&str> = text.lines().skip(at + 1).map(str::trim).take_while(|l| !l.starts_with("fn ")).collect();
            let handed_off_first = body
                .iter()
                .position(|l| *l == "olo_crash::install();")
                .is_some_and(|i| body[..i].iter().any(|l| l.contains("\"sandbox-init\"")) && !body[..i].iter().any(|l| l.contains("tracing") || l.contains("set_var")));
            if !handed_off_first {
                missing.push(rel);
            }
            continue;
        }
        if first != Some("olo_crash::install();") {
            missing.push(f.strip_prefix(&root).unwrap_or(&f).display().to_string());
        }
    }
    assert!(mains >= 49, "only {mains} programs found: the walk is wrong");
    assert!(missing.is_empty(), "these programs' main doesn't start with olo_crash::install(): {missing:?}");
}
