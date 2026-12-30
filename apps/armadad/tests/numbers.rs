//! A cursor or a count given to `oa` that is no whole number is refused before anything is
//! asked of the daemon (ARMADA-HOST-4 B4): read with `.parse().ok()`, a word was taken for
//! none, and `oa watch --since x` was answered from the tree's first event. Every verb that
//! takes a number (the jobs', slots' and Activity's had words of their own), given a word, a
//! negative or the flag twice: exit 2, one set of words naming the flag and what was given,
//! and no connection to its socket. A command's own words after `--` are its own: never
//! read for `oa`'s numbers, and asked of the daemon as they are.
//! A watch with an incomplete filter must never acknowledge an unfiltered page.

use std::io::BufRead as _;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../src/test_dir.rs"]
mod test_dir;

#[test]
fn a_number_oa_cant_read_is_refused_in_words_and_never_asked() {
    use std::os::unix::fs::DirBuilderExt as _;
    let dir = test_dir::TestDir::new("numbers");
    for d in ["home", "state", "rt"] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(d)).unwrap();
    }
    // (A socket where `oa` looks for its daemon, which notes whoever connects.)
    let sock = dir.join("d.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let cases: &[(&[&str], &str)] = &[
        (&["watch", "t", "--since", "x"], "--since takes a whole number, not `x`"),
        (&["watch", "t", "--since", "-5"], "--since takes a whole number, not `-5`"),
        (&["watch", "t", "--since", "5", "--since", "7"], "--since takes a whole number, given once, not `5` and `7`"),
        (&["watch", "t", "--since"], "--since takes a whole number, and none is given"),
        (&["watch", "t", "--timeout", "soon"], "--timeout takes a whole number, not `soon`"),
        (&["watch", "t", "--limit", "all"], "--limit takes a whole number, not `all`"),
        (&["watch", "t", "--ack", "last"], "--ack takes a whole number, not `last`"),
        (&["tree", "up", "t", "--stagger-ms", "1s"], "--stagger-ms takes a whole number, not `1s`"),
        (&["tree", "restore", "t", "--stagger-ms", "-1"], "--stagger-ms takes a whole number, not `-1`"),
        (&["tree", "drain", "t", "--timeout", "2m"], "--timeout takes a whole number, not `2m`"),
        (&["daemon", "hold", "--until", "tomorrow"], "--until takes a whole number, not `tomorrow`"),
        (&["read", "t", "a", "--lines", "many"], "--lines takes a whole number, not `many`"),
        (&["approve", "t", "a", "ap1", "yes"], "CHOICE takes a whole number, not `yes`"),
        (&["activity", "t", "--before", "x"], "--before takes a whole number, not `x`"),
        (&["activity", "t", "--limit", "-1"], "--limit takes a whole number, not `-1`"),
        (&["job", "wait", "j1", "--timeout", "-30"], "--timeout takes a whole number, not `-30`"),
        (&["job", "log", "j1", "--tail", "end"], "--tail takes a whole number, not `end`"),
        (&["job", "list", "t", "--last", "5", "--last", "9"], "--last takes a whole number, given once, not `5` and `9`"),
        (&["screen", "start", "s", "--width", "wide"], "--width takes a whole number, not `wide`"),
        (&["screen", "start", "s", "--height", "800", "--height", "600"], "--height takes a whole number, given once, not `800` and `600`"),
        (&["slot", "exec", "build", "--timeout", "1h", "--", "true"], "--timeout takes a whole number, not `1h`"),
        (&["slot", "exec", "build", "--places", "-2", "--", "true"], "--places takes a whole number, not `-2`"),
        (&["lock", "exec", "db", "--timeout", "x", "--", "true"], "--timeout takes a whole number, not `x`"),
    ];
    let oa = |args: &[&str]| {
        let mut oa = Command::new(env!("CARGO_BIN_EXE_oa"));
        oa.args(args)
            .env("HOME", dir.join("home"))
            .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
            .env("OLO_ARMADA_SOCK", &sock)
            .env("XDG_RUNTIME_DIR", dir.join("rt"));
        for k in ["OLO_ARMADA_AGENT", "OLO_ARMADA_TREE", "OLO_ARMADA_SESSION", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
            oa.env_remove(k);
        }
        oa
    };
    for (args, words) in cases {
        let out = oa(args).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "oa {}: exit {:?}, said {said:?}", args.join(" "), out.status.code());
        assert!(said.contains(words), "oa {}: said {said:?}, not {words:?}", args.join(" "));
        assert!(
            matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "oa {}: it connected to the daemon's socket, refused as it was",
            args.join(" ")
        );
    }

    let request = |args: &[&str]| {
        let mut child = oa(args).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        let conn = loop {
            match listener.accept() {
                Ok((conn, _)) => break conn,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                    if child.try_wait().unwrap().is_some() {
                        return Err(child.wait_with_output().unwrap());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = child.kill();
                    let said = child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default();
                    panic!("oa {}: never asked the daemon ({e}), said {said:?}", args.join(" "));
                }
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&conn).read_line(&mut line).unwrap();
        drop(conn);
        let _ = child.wait();
        let asked: serde_json::Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("oa {}: asked {line:?}: {e}", args.join(" ")));
        Ok(asked)
    };

    // An invalid lookup must not list the whole inbox, and an extra
    // argument to unpin must not remove the first reminder.
    let mut sent = Vec::new();
    for args in [
        &["inbox", "t", "a", "--id=one"][..],
        &["inbox", "t", "a", "--id", "one", "--id", "two"],
        &["inbox", "t", "a", "--id", "--pinned"],
        &["inbox", "t", "a", "--id", "one", "--pinned"],
        &["inbox", "t", "a", "one"],
        &["inbox", "unpin", "t", "a", "one", "two"],
        &["inbox", "unpin", "t", "--pinned", "one"],
        &["inbox", "unpin", "t", "--id=one", "two"],
        &["inbox", "unpin", "--id", "a", "one"],
        &["inbox", "t", "--pinned"],
        &["inbox", "t", "--id"],
    ] {
        match request(args) {
            Err(refusal) => assert!(refusal.status.code() == Some(2) && String::from_utf8_lossy(&refusal.stderr).contains("oa inbox"), "{args:?}: {refusal:?}"),
            Ok(call) => sent.push((args, call["request"].clone())),
        }
    }
    assert!(sent.is_empty(), "malformed inbox requests reached the daemon: {sent:?}");
    for tree in ["t", "unpin"] {
        for (args, method) in [(&["--json", "inbox", tree, "--build", "--id", "one"][..], "inbox_get"), (&["inbox", "unpin", tree, "--build", "one", "--json"], "inbox_unpin")] {
            let call = request(args).unwrap();
            assert_eq!(call["request"]["method"], method);
            assert_eq!(call["request"]["params"], serde_json::json!({"tree_id":tree, "handle":"--build", "item_id":"one"}));
        }
        for (args, pinned) in [(&["inbox", tree, "--build"][..], false), (&["inbox", tree, "--build", "--pinned"], true)] {
            let call = request(args).unwrap();
            assert_eq!(call["request"]["method"], "inbox_list");
            assert_eq!(call["request"]["params"], serde_json::json!({"tree_id":tree,"handle":"--build","pinned_only":pinned}));
        }
    }

    // Unrecognized words must not turn a filtered watch into an
    // acknowledgment of every event in the role's inbox.
    let mut asked = Vec::new();
    for extra in ["--kind=agent_idle", "--handle=builder", "--hanlde", "--limit=2", "builder"] {
        let args = ["--json", "watch", "t", "--role", "lead", "--auto-ack", extra];
        match request(&args) {
            Err(refusal) => assert!(refusal.status.code() == Some(2) && String::from_utf8_lossy(&refusal.stderr).contains(extra), "{extra}: {refusal:?}"),
            Ok(page) => asked.push((extra, page["request"]["params"].clone())),
        }
    }
    assert!(asked.is_empty(), "an unexpected word reached the daemon: {asked:?}");

    // A missing last filter used to turn this into a watch of every event.
    // With --auto-ack that can also move the role's saved cursor.
    for (args, missing) in [
        (&["watch", "t", "--role", "lead", "--auto-ack", "--timeout", "0", "--kind"][..], "--kind"),
        (&["watch", "t", "--handle", "a", "--handle", "--full"], "--handle"),
        (&["watch", "t", "--kind", "agent_idle", "--kind", ", "], "--kind"),
        (&["watch", "t", "--handle", ""], "--handle"),
        (&["watch", "t", "--role"], "--role"),
        (&["watch", "t", "--role", "lead", "--role", "builder"], "--role"),
    ] {
        let refusal = request(args).expect_err("a watch with a missing value reached the daemon");
        let said = String::from_utf8_lossy(&refusal.stderr);
        assert!(refusal.status.code() == Some(2) && said.contains(missing), "oa {args:?}: {refusal:?}");
    }
    let ack = request(&["--json", "watch", "t", "--ack", "3", "--role", "lead"]).unwrap();
    assert_eq!(ack["request"]["params"]["ack_seq"], 3);
    let page = request(&[
        "watch",
        "t",
        "--json",
        "--role",
        "lead",
        "--auto-ack",
        "--since",
        "4",
        "--timeout",
        "0",
        "--limit",
        "7",
        "--full",
        "--handle",
        "a,b",
        "--kind",
        "agent_idle,agent_done",
        "--handle",
        "--build",
        "--kind",
        "agent_exited",
    ])
    .unwrap();
    let params = &page["request"]["params"];
    assert_eq!(params["handles"], serde_json::json!(["a", "b", "--build"]));
    assert_eq!(params["kinds"], serde_json::json!(["agent_idle", "agent_done", "agent_exited"]));
    assert_eq!(params["role_cursor"], "lead");
    assert!(params["auto_ack"] == true && params["full"] == true && params["limit"] == 7 && params["since"] == 4 && params["timeout_secs"] == 0, "{page}");

    // (A screen's command, its own `--width` too: asked of the daemon as it is, the screen's
    // numbers read before `--` alone. Before, the command's `--width 600` was the screen's.)
    let asked_for: &[(&[&str], u64, &[&str])] = &[
        (&["screen", "start", "s", "--", "prog", "--width", "wide"], 1280, &["prog", "--width", "wide"]),
        (&["screen", "start", "s", "--width", "800", "--", "prog", "--width", "600"], 800, &["prog", "--width", "600"]),
        (&["screen", "start", "s", "--", "prog", "--width"], 1280, &["prog", "--width"]),
    ];
    for (args, width, command) in asked_for {
        let asked = request(args).unwrap();
        fn screen(v: &serde_json::Value) -> Option<&serde_json::Value> {
            match v {
                serde_json::Value::Object(o) if o.contains_key("initial_command") => Some(v),
                serde_json::Value::Object(o) => o.values().find_map(screen),
                _ => None,
            }
        }
        let made = screen(&asked).unwrap_or_else(|| panic!("oa {}: asked no screen: {asked}", args.join(" ")));
        assert_eq!((&made["width"], &made["initial_command"]), (&serde_json::json!(width), &serde_json::json!(command)), "oa {}: asked {asked}", args.join(" "));
    }
}
