use std::os::unix::fs::DirBuilderExt as _;
use std::process::Command;

#[path = "../src/test_dir.rs"]
mod test_dir;

#[test]
fn tree_verbs_print_their_help_without_a_daemon() {
    let dir = test_dir::TestDir::new("tree-help");
    std::fs::DirBuilder::new().mode(0o700).create(dir.join("run")).unwrap();
    let oa = |verb: &str, flag: &str| {
        Command::new(env!("CARGO_BIN_EXE_oa"))
            .args(verb.split_whitespace())
            .arg(flag)
            .env("HOME", dir.as_ref())
            .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
            .env("OLO_ARMADA_SOCK", dir.join("run/daemon.sock"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env_remove("OLO_ARMADA_AGENT")
            .env_remove("OLO_ARMADA_TREE")
            .env_remove("OLO_ARMADA_SESSION")
            .output()
            .unwrap()
    };

    let verbs = [
        "activity",
        "who",
        "project rename",
        "project folder",
        "tree get",
        "tree export",
        "tree up",
        "tree adopt",
        "tree pause",
        "tree drain",
        "tree restore",
        "agent show",
        "agent add",
        "agent upsert",
        "agent set",
        "lead launch",
        "assist",
        "start",
        "stop",
        "prune",
        "fork",
        "read",
        "ack-drain",
        "wait-state",
        "status-note",
        "session import",
        "session use",
        "session list",
        "wait",
        "watch",
        "last",
        "send",
        "tell",
        "reply",
        "thread",
        "inbox",
        "inbox unpin",
        "reminder list",
        "reminder add",
        "reminder edit",
        "reminder rm",
        "reminder give",
        "approve",
        "answer",
        "slow-menu",
        "key",
        "verb",
        "job run",
        "job list",
        "job archive --ended",
        "board get",
        "board add",
        "board rm",
        "board move",
        "pin set",
        "pin data",
        "pin look",
        "pin collapse",
        "pin expand",
        "pin unfold",
        "pin attention",
        "pin answer",
        "pin press",
        "pin list",
        "pin rm",
        "pin source",
        "pin file",
        "file list",
        "file rm",
        "file pasted",
        "screen paste-secret",
        "vault list",
        "vault add",
        "vault import",
        "vault get",
        "vault rm",
    ];
    for verb in verbs {
        for flag in ["--help", "-h"] {
            let out = oa(verb, flag);
            let usage = String::from_utf8(out.stdout).unwrap();
            let err = String::from_utf8(out.stderr).unwrap();
            let canonical = if verb == "agent upsert" { "agent add" } else { verb };
            assert!(out.status.success() && err.is_empty(), "oa {verb} {flag}: {err}");
            let of = if matches!(verb, "reply" | "thread") { "ID" } else { "TREE" };
            assert!(usage.contains(&format!("oa {canonical} {of}")), "oa {verb} {flag}: {usage}");
            assert!(!usage.contains("oa <COMMAND>"), "{usage}");
        }
    }
    let out = oa("job run site answer -- echo", "--help");
    assert!(!out.status.success() && out.stdout.is_empty(), "the job's command was treated as a help request");
}
