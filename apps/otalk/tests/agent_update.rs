//! A checked answer crosses the pilot process boundary. Only the update
//! window can accept it, even after the client that proposed it exits.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result};
use otalk_package::Registry;
use otalk_tools::requests;
use serde_json::{Value, json};

const APP: &str = "databases";
const PRIVATE: &str = "invoice note 63718";

fn pilot(home: &Path, args: &[&str], message: Option<&Value>) -> Result<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_otalk"))
        .env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("OLO_POOL_PORT", "0")
        .env("OLO_POOL_PROXY_PORT", "0")
        .env("OLO_REX_AGENTS_DIR", home.join("agents"))
        .arg("--profile")
        .arg(home.join("profile"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(message) = message {
        writeln!(child.stdin.take().unwrap(), "{message}")?;
    }
    let output = child.wait_with_output()?;
    assert!(output.status.success(), "{args:?} failed. {}", String::from_utf8_lossy(&output.stderr));
    if let Some(msg) = message
        && matches!(msg["op"].as_str(), Some("update_info" | "update_plan"))
    {
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains(PRIVATE), "The update client exposed private window or request data.");
        }
    }
    let reply: Value = serde_json::from_slice(&output.stdout)?;
    if let Some(msg) = message {
        assert_eq!(reply["id"], msg["id"]);
    }
    Ok(reply)
}

#[test]
fn a_conflicting_update_returns_a_checked_answer_without_changing_the_live_app() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("otalk-update-").tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
    let home = temp.path();
    let registry = Registry::new(home.join("profile"));
    let archive = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/otalk-examples/history/databases-v1");
    let original = pilot(home, &["install", archive], None)?;
    let mut local = registry.edit(APP)?;
    let original_text = String::from_utf8(local.base.files["app.otalk"].clone())?;
    let mine = original_text.replacen("width 920", "width 944", 1);
    local.base.files.insert("app.otalk".into(), mine.clone().into_bytes());
    let live = otalk_tools::activate(&registry, &local, "local editor")?;
    let base = &live.revision;
    // A saved control value and a separate question are both private
    // even when they belong to the same app and revision.
    assert!(requests::ask(&registry, APP, "other-request", base, None, PRIVATE)?.is_none());
    let windows = registry.active_path(APP)?.with_file_name("window-drafts");
    std::fs::create_dir_all(&windows)?;
    let window = json!({"app":APP,"window":1,"version":1,"revision":base,"size":[944,620],"state":{"mode":"query"},"inputs":{"query":PRIVATE},"scroll":{}});
    std::fs::write(windows.join("window-1.json"), window.to_string())?;

    let mut incoming = otalk_examples::demo(APP)?;
    let target = incoming.manifest.version;
    let nonce = local.id.replace('-', "");
    let question = format!("update-{target}-{nonce}");
    let wrong = format!("update-{}-{nonce}", target + 1);
    let ask = |id: &str| requests::ask(&registry, APP, id, base, None, "Keep my window width and take the new database views.");
    assert!(ask(&wrong).is_err());
    assert!(ask(&question)?.is_none());

    let send = |id: &str, mut msg: Value| -> Result<Value> {
        msg["version"] = json!(1);
        msg["app"] = json!(APP);
        msg["id"] = json!(id);
        if msg["base"].is_null() {
            msg["base"] = json!(base);
        }
        pilot(home, &["client"], Some(&msg))
    };
    let wrong_version = send("wrong", json!({"op":"update_info","request":wrong}))?;
    assert_eq!(wrong_version["ok"], false);
    let stale = send("stale", json!({"op":"update_info","request":question,"base":original["revision"]}))?;
    assert_eq!(stale["error"]["code"], "conflict");
    let hidden = send("window", json!({"op":"update_info","request":question,"path":"window-drafts/window-1.json"}))?;
    assert_eq!(hidden["ok"], false);
    let overview = send("summary", json!({"op":"update_info","request":question}))?;
    let notes = overview["result"]["upstream_notes"].as_array().context("Missing bundled changes")?;
    assert!(!notes.is_empty() && notes.iter().all(|note| note.as_str().is_some_and(|text| !text.contains("{databases."))));
    assert!(overview["result"].get("current").is_none());
    let info = send("sources", json!({"op":"update_info","request":question,"path":"app.otalk"}))?;
    assert_eq!(info["ok"], true, "{info}");
    let sources = &info["result"];
    assert_eq!(sources["from"], 1);
    assert_eq!(sources["to"], target);
    assert_eq!(sources["conflicts"], json!(["app.otalk"]));
    assert_eq!(sources["original"], original_text);
    assert_eq!(sources["current"], mine);
    let upstream = sources["upstream"].as_str().context("Missing bundled source")?;
    assert_eq!(upstream.as_bytes(), incoming.files["app.otalk"].as_slice());

    // Even a valid ordinary draft for this revision cannot answer the update.
    let ordinary = send("resize", json!({"op":"batch","edits":[{"edit":"replace","path":"app.otalk","old":"height 620","new":"height 660"}]}))?;
    assert_eq!(ordinary["result"]["valid"], true, "{ordinary}");
    let reply = send("reply", json!({"op":"reply","request":question,"draft":ordinary["result"]["draft"]}))?;
    assert_eq!(reply["ok"], false);

    let summary = "The window stays 944 points wide and includes the updated views.";
    let plan = |id: &str, old: &str, new: &str, submit: bool| {
        send(
            id,
            json!({
                "op":"update_plan","request":question,"submit":submit,"summary":summary,
                "choices":{"app.otalk":"update"},"edits":[{"edit":"replace","path":"app.otalk","old":old,"new":new}]
            }),
        )
    };
    let broken = plan("broken", r#"id: "browser""#, r#"id: "missing-grid""#, true)?;
    assert_eq!(broken["ok"], true, "{broken}");
    assert_eq!(broken["result"]["valid"], false, "{broken}");
    assert_eq!(broken["result"]["submitted"], false);
    assert!(requests::update_answer(&registry, APP, &question, base)?.is_none());

    let width = upstream.lines().map(str::trim).find(|s| s.starts_with("width ")).context("Missing window width")?;
    let checked = plan("preview", width, "width 944", false)?;
    assert_eq!(checked["result"]["valid"], true, "{checked}");
    assert_eq!(checked["result"]["submitted"], false);
    assert!(requests::update_answer(&registry, APP, &question, base)?.is_none());
    let sent = plan("keep-width", width, "width 944", true)?;
    assert_eq!(sent["ok"], true, "{sent}");
    assert_eq!(sent["revision"], base.as_str());
    let receipt = &sent["result"];
    assert_eq!(receipt["valid"], true);
    assert_eq!(receipt["submitted"], true);
    assert_eq!(receipt["applied"], false);
    let activation = send("activate", json!({"op":"apply","draft":receipt["draft"]}))?;
    assert_eq!(activation["ok"], false);
    let (draft, explanation) = requests::update_answer(&registry, APP, &question, base)?.context("Missing answer for review")?;
    assert_eq!(explanation.summary.as_deref(), Some(summary));
    assert_eq!(receipt["draft"], draft.id);
    incoming.files.insert("app.otalk".into(), upstream.replacen(width, "width 944", 1).into_bytes());
    assert!(draft.base == incoming, "The reviewed version must keep the local width and all the new package files.");
    assert_eq!(std::fs::read_to_string(windows.join("window-1.json"))?, window.to_string());
    assert_eq!(registry.status(APP)?, live);
    Ok(())
}
