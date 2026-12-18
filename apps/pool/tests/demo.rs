//! Token Manager's demo (`OLO_POOL_DEMO`: made-up accounts, for pictures and
//! the lint) is no pool, and writes nothing of the person's, whatever
//! home it runs in. The built program is run as a person runs it, HOME and
//! every XDG folder of its own in scratch, no display.
//!
//! `olo-pool --put-back` in it is refused, the clients' settings and the
//! pool's record of them left byte for byte, and nothing made beside them.
//! Until 2026-12-09 it put the clients back as the pool does: Claude Code's
//! settings and the record written, and the record's lock made (found-8).
//!
//! `--off`, `--on`, `--restart` and `--restart-codex-service` in it are
//! refused, and ask nothing: neither the pool listening in that home nor
//! Codex's daemon of that home. Until 2026-12-10 they asked them, so a
//! demo run in a person's own home turned their pool off, on or restarted
//! it, and restarted their Codex daemon.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    collections::BTreeMap,
    io::{BufRead as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Everything under `root`: each folder (None) and each file with what
/// it holds.
fn everything(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), None);
                folders.push(path);
            } else {
                found.insert(path.clone(), Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    found
}

/// A person's folders, made in `s`: their home (with Claude Code's and
/// Codex's folders) and each XDG folder.
fn home(s: &tempfile::TempDir) {
    for d in ["home/.claude", "home/.codex", "config/olo", "state/olo", "cache", "data", "run"] {
        std::fs::create_dir_all(s.path().join(d)).unwrap();
    }
    std::fs::set_permissions(s.path().join("run"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
}

/// `olo-pool ARGS` run in the demo, as a person runs it in `s`'s home:
/// HOME and every XDG folder there, nothing else of this account's.
fn demo(s: &tempfile::TempDir, args: &[&str]) -> Output {
    let at = |p: &str| s.path().join(p);
    Command::new(env!("CARGO_BIN_EXE_olo-pool"))
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", at("home"))
        .env("XDG_CONFIG_HOME", at("config"))
        .env("XDG_STATE_HOME", at("state"))
        .env("XDG_CACHE_HOME", at("cache"))
        .env("XDG_DATA_HOME", at("data"))
        .env("XDG_RUNTIME_DIR", at("run"))
        .env("OLO_POOL_DEMO", "1")
        .output()
        .unwrap()
}

#[test]
fn the_demo_puts_no_client_back() {
    let s = test_dir::new("demo-");
    let at = |p: &str| s.path().join(p);
    home(&s);
    // (Sam's clients pointed at the pool, as a pool here left them, and
    // its record of the proxy they had before.)
    std::fs::write(at("home/.claude/settings.json"), "{\n  \"env\": {\n    \"HTTPS_PROXY\": \"http://127.0.0.1:17892\",\n    \"NO_PROXY\": \"localhost,127.0.0.1,::1\"\n  }\n}\n").unwrap();
    std::fs::write(at("home/.codex/.env"), "HTTPS_PROXY=http://127.0.0.1:17892\nNO_PROXY=localhost,127.0.0.1,::1\n").unwrap();
    std::fs::write(at("config/olo/pool-clients.json"), "{\n  \"claude\": {\n    \"HTTPS_PROXY\": \"http://proxy.example:3128\",\n    \"NO_PROXY\": null\n  },\n  \"codex\": {\n    \"HTTPS_PROXY\": \"http://proxy.example:3128\",\n    \"NO_PROXY\": null\n  }\n}\n").unwrap();
    let before = everything(s.path());
    for client in ["claude", "codex"] {
        let out = demo(&s, &["--put-back", client]);
        assert!(!out.status.success(), "{client}: refused in the demo: {}", String::from_utf8_lossy(&out.stdout));
        assert!(everything(s.path()) == before, "{client}: every file as it was, and none made");
    }
}

/// `olo-pool FLAG` in the demo, with a pool's stand-in listening where the
/// pool of that home listens (`state/olo/pool.sock`), answering each asking
/// as the pool does: refused, and the stand-in asked nothing.
fn asks_no_pool(flag: &str) {
    let s = test_dir::new("demo-");
    home(&s);
    let listener = std::os::unix::net::UnixListener::bind(s.path().join("state/olo/pool.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (asked, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let pool = {
        let (asked, stop) = (asked.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut c, _)) => {
                        c.set_nonblocking(false).unwrap();
                        let mut line = String::new();
                        let _ = std::io::BufReader::new(&c).read_line(&mut line);
                        asked.fetch_add(1, Ordering::SeqCst);
                        let _ = c.write_all(b"{}\n");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) => panic!("the pool's stand-in: {e}"),
                }
            }
        })
    };
    let out = demo(&s, &[flag]);
    stop.store(true, Ordering::SeqCst);
    pool.join().unwrap();
    assert!(!out.status.success(), "{flag}: refused in the demo: {}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(asked.load(Ordering::SeqCst), 0, "{flag}: the pool of the home the demo ran in was asked");
}

#[test]
fn the_demo_turns_no_pool_off() {
    asks_no_pool("--off");
}

#[test]
fn the_demo_turns_no_pool_on() {
    asks_no_pool("--on");
}

#[test]
fn the_demo_restarts_no_pool() {
    asks_no_pool("--restart");
}

/// A process of the test's own, ended when it is dropped.
struct StandIn(std::process::Child);

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `olo-pool --restart-codex-service` in the demo, with Codex's daemon of
/// that home a stand-in, and Codex's program for it one that says in a file
/// that it ran: refused, the program never run, the stand-in still running.
#[test]
fn the_demo_restarts_no_codex_service() {
    let s = test_dir::new("demo-");
    let at = |p: &str| s.path().join(p);
    home(&s);
    // (A stand-in for Codex's daemon: a program called with `app-server`, as
    // Codex's daemon is, run in the scratch home, its pid file where Codex
    // keeps it. A loop of short sleeps, so nothing of it outlives the test
    // by more than one, and none holds the test's output: ended with the
    // test, whatever its end.)
    let mut daemon = StandIn(
        Command::new("/bin/sh")
            .args(["-c", "while :; do sleep 0.2; done; :", "app-server"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", at("home"))
            .current_dir(at("home"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = daemon.0.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let ticks: u64 = stat[stat.rfind(')').unwrap() + 1..].split_whitespace().nth(19).unwrap().parse().unwrap();
    std::fs::create_dir_all(at("home/.codex/app-server-daemon")).unwrap();
    std::fs::write(at("home/.codex/app-server-daemon/daemon.pid"), format!("{{\"pid\":{pid},\"processIdentity\":{{\"startTicks\":{ticks}}}}}")).unwrap();
    // (Codex's program, where its updater keeps it: run, it writes `ran`.)
    let (codex, ran) = (at("home/.codex/packages/app-server-daemon/current/bin/codex"), at("ran"));
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    std::fs::write(&codex, format!("#!/bin/sh\necho \"$@\" > '{}'\n", ran.display())).unwrap();
    std::fs::set_permissions(&codex, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let out = demo(&s, &["--restart-codex-service"]);
    let running = daemon.0.try_wait().unwrap().is_none();
    drop(daemon);
    assert!(!out.status.success(), "refused in the demo: {}", String::from_utf8_lossy(&out.stdout));
    assert!(!ran.exists(), "Codex's daemon of the home the demo ran in was restarted ({:?})", std::fs::read_to_string(&ran));
    assert!(running, "Codex's daemon of the home the demo ran in was ended");
}
