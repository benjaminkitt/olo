//! `oa screen stop` given several screens asks the daemon to stop each, one refused never
//! stopping the rest, and says what became of each, ending 1 where any was refused; `oa
//! screen list --tree` lists that project's screens alone. (Before: `oa screen stop web mail
//! api` stopped web alone and said nothing of the others; a person's list had every
//! project's screens and the account's, with no way to ask for one project's.)

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use olo_armada_proto::{RemoteScreenInfo, Request, ResponseData, RpcEnvelope, RpcReply};

#[path = "../src/test_dir.rs"]
mod test_dir;

/// A screen as the daemon lists it: `name` of project `tree` (none: the account's).
fn screen(name: &str, tree: Option<&str>, running: bool) -> RemoteScreenInfo {
    RemoteScreenInfo { screen_id: name.into(), name: name.into(), width: 1280, height: 800, scale_pct: 100, running, tree_id: tree.map(str::to_owned), ..Default::default() }
}

/// A stand-in for the daemon on a socket in `dir`: it stops any screen but `mail`, which it
/// refuses as the daemon refuses a screen a person controls, and lists website's web and
/// mail, billing's ledger and the account's scratch. What it was asked, as it came.
fn stand_in(dir: &Path) -> (PathBuf, Arc<Mutex<Vec<String>>>) {
    let sock = dir.join("d.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&asked);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut line = String::new();
            if BufReader::new(&conn).read_line(&mut line).is_err() {
                continue;
            }
            let env: RpcEnvelope = serde_json::from_str(&line).unwrap();
            let reply = match env.request {
                Request::ScreenStop { screen_id } if screen_id == "mail" => {
                    kept.lock().unwrap().push("stop mail".to_owned());
                    RpcReply::err(env.id, "screen_error", "dana is controlling screen mail: hand it back before stopping it")
                }
                Request::ScreenStop { screen_id } => {
                    kept.lock().unwrap().push(format!("stop {screen_id}"));
                    RpcReply::ok(env.id, ResponseData::Screen(screen(&screen_id, Some("website"), false)))
                }
                Request::ScreenList => {
                    kept.lock().unwrap().push("list".to_owned());
                    RpcReply::ok(env.id, ResponseData::Screens(vec![screen("web", Some("website"), true), screen("mail", Some("website"), true), screen("ledger", Some("billing"), true), screen("scratch", None, false)]))
                }
                other => panic!("the stand-in was asked {other:?}"),
            };
            let mut wire = serde_json::to_value(&reply).unwrap();
            if let Some(rows) = wire.get_mut("data").and_then(|data| data.get_mut("data")).and_then(serde_json::Value::as_array_mut) {
                for row in rows.iter_mut().filter(|r| r["screen_id"] == "mail") {
                    row["running"] = false.into();
                    row["restart_limit_reached"] = true.into();
                }
            }
            let _ = conn.write_all(format!("{wire}\n").as_bytes());
        }
    });
    (sock, asked)
}

/// `oa screen ARGS…` on `sock`, as a person runs it: its code, its output and its errors.
fn oa(dir: &Path, sock: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_olo-armadad"))
        .arg0("oa")
        .arg("screen")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("USER", "dana")
        .env("OLO_ARMADA_STATE_DIR", dir.join("state"))
        .env("OLO_ARMADA_SOCK", sock)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn several_screens_are_stopped_each_and_one_projects_listed() {
    let dir = test_dir::TestDir::new("oa-screens");
    let (sock, asked) = stand_in(&dir);

    let (code, out, err) = oa(&dir, &sock, &["stop", "web", "mail", "api"]);
    assert_eq!(*asked.lock().unwrap(), ["stop web", "stop mail", "stop api"], "not each in turn, or the refusal stopped the rest");
    assert_eq!(code, 1, "a refusal among them ended 0: {out}{err}");
    assert!(out.contains("screen web (web)") && out.contains("screen api (api)"), "what was stopped isn't said: {out}");
    assert!(err.contains("mail: dana is controlling screen mail: hand it back before stopping it"), "the refusal isn't said with its screen: {err}");

    asked.lock().unwrap().clear();
    let (code, out, err) = oa(&dir, &sock, &["list", "--tree", "website"]);
    assert_eq!(code, 0, "{err}");
    let listed: Vec<&str> = out.lines().filter_map(|l| l.split_whitespace().next()).collect();
    assert_eq!(listed, ["web", "mail"], "not website's alone: {out}");
    assert!(out.lines().any(|l| l.starts_with("mail ") && l.contains("window server reached its restart limit")), "{out}");
    let (code, out, _) = oa(&dir, &sock, &["list", "--tree", "website", "--json"]);
    assert_eq!(code, 0);
    let said: serde_json::Value = serde_json::from_str(&out).unwrap();
    let ids: Vec<&str> = said["data"]["data"].as_array().map(|a| a.iter().filter_map(|s| s["screen_id"].as_str()).collect()).unwrap_or_default();
    assert_eq!(ids, ["web", "mail"], "{said}");
    assert!(said["data"]["data"][0].get("restart_limit_reached").is_none());
    assert_eq!(said["data"]["data"][1]["restart_limit_reached"], true);
    let (code, _, err) = oa(&dir, &sock, &["list", "--tree"]);
    assert_eq!((code, err.contains("--tree takes a project's id")), (2, true), "{err}");
}
