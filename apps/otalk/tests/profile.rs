//! Start the actual binary with a fresh home. No desktop, source tree or agent
//! is available to a window probe. The record owner starts on demand.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Pilot(TempDir);

impl Pilot {
    fn new() -> Self {
        Self(tempfile::Builder::new().prefix("otalk-test-").tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into())).unwrap())
    }

    fn run(&self, profile: &str, args: &[&str], msg: Option<Value>) -> Output {
        let root = self.0.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_otalk"))
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_RUNTIME_DIR", root)
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REX_AGENTS_DIR", root.join("none"))
            .arg("--profile")
            .arg(root.join(profile))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(msg) = msg {
            writeln!(child.stdin.take().unwrap(), "{msg}").unwrap();
        }
        child.wait_with_output().unwrap()
    }

    fn ok(&self, profile: &str, args: &[&str]) -> Value {
        let output = self.run(profile, args, None);
        assert!(output.status.success(), "{args:?} failed. {}\n{}", String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn request(&self, message: Value) -> Value {
        let out = self.run("atlas", &["client"], Some(message));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

#[test]
fn tracker_applies_the_saved_view_to_each_new_window() {
    let pilot = Pilot::new();
    pilot.ok("folders", &["demo", "tracker", "--no-open"]);
    let layout = || {
        let preview = pilot.ok("folders", &["preview", "tracker"]);
        let nodes = preview["preview"]["view"]["nodes"].as_array().unwrap();
        let folder = nodes.iter().find(|n| n["key"] == "folder").expect("a folder in the new window");
        folder["props"]["mode"].clone()
    };
    assert_eq!(layout(), "columns");
    pilot.ok("folders", &["setting", "tracker", "initialView", r#""icons""#]);
    assert_eq!(layout(), "icons");
    pilot.ok("folders", &["probe", "tracker"]);
    pilot.ok("folders", &["rollback", "tracker"]);
    assert_eq!(layout(), "columns");
}

#[test]
fn version_does_not_open_or_upgrade_a_profile() {
    let pilot = Pilot::new();
    let versions = pilot.ok("unused", &["version"]);
    for key in ["host", "language", "kit", "package", "window", "database", "client", "data", "worker", "sharing"] {
        assert!(versions[key].as_u64().is_some_and(|v| v > 0), "{key}");
    }
    assert!(!pilot.0.path().join("unused").exists());
}

#[test]
fn two_profiles_exchange_source_and_restore_shared_records_only() {
    let pilot = Pilot::new();
    for name in ["atlas", "rae", "blank"] {
        let installed = pilot.ok(name, &["init", name]);
        assert_eq!(installed["installed"].as_array().unwrap().len(), 3);
    }
    assert!(!pilot.run("atlas", &["init", "rae"], None).status.success());
    for id in ["hours", "billing", "notebook"] {
        assert!(pilot.ok("atlas", &["probe", id])["controls"].as_u64().unwrap() > 1);
    }
    let first = pilot.ok("atlas", &["status", "hours"]);
    let layer = otalk_examples::layers().into_iter().find(|(id, _)| *id == "weekly-totals").unwrap().1;
    std::fs::write(pilot.0.path().join("week.otalk"), layer).unwrap();
    let second = pilot.ok("atlas", &["layer", "hours", "add", "week.otalk"]);
    assert_ne!(second["revision"], first["revision"]);
    assert_eq!(second["layers"], json!(["weekly-totals"]));
    pilot.ok("atlas", &["probe", "hours"]);
    pilot.ok("atlas", &["probe", "hours", "--safe"]);
    pilot.ok("atlas", &["export-layer", "hours", "weekly-totals", "week.pack"]);
    pilot.ok("rae", &["layer", "hours", "add", "week.pack"]);
    let preview = pilot.ok("rae", &["preview", "hours"]).to_string();
    assert!(preview.contains("Juniper") && !preview.contains("Pier plan"));
    let backup = pilot.ok("atlas", &["backup", "shared.json"]);
    assert_eq!(backup["done"], true);
    let file = std::fs::read_to_string(pilot.0.path().join("shared.json")).unwrap();
    assert!(file.contains("Pier plan") && !file.contains("keep "));
    assert_eq!(pilot.ok("blank", &["restore", "shared.json"])["done"], true);
    let count = pilot.ok("blank", &["records"]);
    assert_eq!(count.as_array().unwrap().iter().find(|v| v["name"] == "Entry").unwrap()["count"], 4);
    assert!(!pilot.run("blank", &["restore", "shared.json"], None).status.success());
    assert!(!pilot.run("rae", &["backup", "shared.json"], None).status.success());
    pilot.ok("atlas", &["rollback", "hours"]);
    assert!(pilot.ok("atlas", &["status", "hours"])["layers"].as_array().unwrap().is_empty());
    assert_eq!(pilot.ok("rae", &["status", "hours"])["layers"], json!(["weekly-totals"]));
}

#[test]
fn client_refuses_grants_and_stale_requests_even_after_restart() {
    let pilot = Pilot::new();
    pilot.ok("atlas", &["init", "atlas"]);
    let response = pilot.request(json!({"version":1,"app":"hours","op":"discover","id":"read"}));
    assert_eq!(response["ok"], true);
    let base = response["revision"].clone();
    assert!(base.is_string());
    let denied = pilot.request(json!({"version":1,"app":"hours","op":"grant","id":"grant","base":base}));
    assert_eq!(denied["ok"], false);
    let source = otalk_examples::layers().into_iter().find(|(id, _)| *id == "weekly-totals").unwrap().1;
    let batch = pilot.request(json!({"version":1,"app":"hours","op":"batch","id":"draft","base":base,
        "expect":[{"rule":"hours.week.totals","name":"Changing groups keeps the weekly total.","assertion":"screen.has(\"Harbor total\")"}],
        "edits":[{"edit":"write","path":"layers/weekly-totals.otalk","text":source}]}));
    assert_eq!(batch["result"]["valid"], true, "{batch}");
    let check = pilot.ok("atlas", &["migration", "hours", batch["result"]["draft"].as_str().unwrap()]);
    assert_eq!(check["converted"], json!({}));
    assert_eq!(check["fields"], json!([]));
    assert_eq!(pilot.ok("atlas", &["status", "hours"])["revision"], base);
    let apply = json!({"version":1,"app":"hours","op":"apply","id":"switch","base":base,"draft":batch["result"]["draft"]});
    let receipt = pilot.request(apply.clone());
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(pilot.request(apply), receipt);
    let stale = pilot.request(json!({"version":1,"app":"hours","op":"undo","base":base,"id":"stale"}));
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(pilot.ok("atlas", &["status", "hours"])["revision"], receipt["revision"]);
}

#[test]
fn duplicate_app_declarations_leave_the_installed_source_and_agent_draft_intact() -> anyhow::Result<()> {
    let p = Pilot::new();
    let package = |dir: &str, id: &str, title: &str, source: &str, version| {
        let mut package = otalk_package::Package::create(source, title, "local")?;
        package.manifest.id = id.into();
        package.manifest.version = version;
        package.write_dir(p.0.path().join(dir))
    };
    package("first", "original", "Counter", "meter", 1)?;
    package("another", "second", "Other", "meter", 1)?;
    package("same-title", "third", "Counter", "counter", 1)?;
    package("upgrade", "third", "Counter", "meter", 2)?;
    let first = p.ok("atlas", &["install", "first"]);
    let refused = |action, dir| {
        let output = p.run("atlas", &[action, dir], None);
        assert!(!output.status.success(), "{action} {dir}");
        String::from_utf8(output.stderr).unwrap()
    };
    for action in ["check-source", "install"] {
        let error = refused(action, "another");
        assert!(["original", "second", "app Meter", "app.otalk"].iter().all(|s| error.contains(*s)), "{error}");
    }
    assert_eq!(p.ok("atlas", &["list"]), json!([first]));
    p.ok("atlas", &["probe", "original"]);
    let third = p.ok("atlas", &["install", "same-title"]);
    p.ok("atlas", &["probe", "third"]);
    let base = &third["revision"];
    let batch = p.request(json!({"id":"rename","op":"batch","version":1,"app":"third","base":base,
        "edits":[{"edit":"replace","path":"app.otalk","old":"app Counter","new":"app Meter"}]}));
    let draft = &batch["result"]["draft"];
    assert_eq!(batch["result"]["valid"], false, "{batch}");
    assert!(batch["result"]["diagnostics"].to_string().contains("original"));
    let apply = p.request(json!({"id":"apply","op":"apply","version":1,"app":"third","base":base,"draft":draft}));
    assert_eq!(apply["ok"], false, "{apply}");
    assert!(refused("update", "upgrade").contains("app Meter"));
    let saved = p.request(json!({"id":"read","op":"read","version":1,"app":"third","draft":draft,"path":"app.otalk"}));
    assert!(saved["result"]["text"].as_str().unwrap().contains("app Meter"));
    assert_eq!(p.ok("atlas", &["status", "third"]), third);
    assert_eq!(p.ok("atlas", &["status", "original"]), first);
    p.ok("atlas", &["probe", "third"]);

    // The update changes the receipt immediately. The record store still
    // has the old name until the next launch.
    package("renamed", "original", "Counter", "tally", 2)?;
    p.ok("atlas", &["update", "renamed"]);
    assert!(refused("install", "another").contains("original"));
    p.ok("atlas", &["probe", "original"]);
    p.ok("atlas", &["install", "another"]);
    p.ok("atlas", &["probe", "second"]);
    Ok(())
}

#[test]
fn exported_package_installs_offline_and_removal_keeps_its_identity() {
    let p = Pilot::new();
    p.ok("sender", &["init", "blank"]);
    let blocked = p.ok("sender", &["plan-removal", "hours"]);
    assert_eq!(blocked["can_remove"], false);
    assert_eq!(blocked["consumers"][0]["id"], "billing");
    p.ok("sender", &["export", "hours", "hours.pack"]);
    let receipt = p.ok("clean", &["install", "hours.pack"]);
    assert_eq!(receipt["id"], "hours");
    let plan = p.ok("clean", &["plan-removal", "hours"]);
    assert_eq!(plan["can_remove"], true);
    assert_eq!(plan["exports"][0], json!(["export", "hours", "hours.otpack"]));
    assert!(plan["keep"].as_array().unwrap().contains(&json!("shared records")));
    assert_eq!(p.ok("clean", &["status", "hours"]), receipt);
    p.ok("clean", &["disable", "hours"]);
    assert!(!p.run("clean", &["probe", "hours"], None).status.success());
    p.ok("clean", &["enable", "hours"]);
    p.ok("clean", &["remove", "hours"]);
    assert!(!p.run("clean", &["probe", "hours"], None).status.success());
    let restored = p.ok("clean", &["install", "hours.pack"]);
    assert_eq!(restored["base_sha256"], receipt["base_sha256"]);
    assert!(!Path::new(&p.0.path().join("clean/.fixture")).exists());
}

#[test]
fn disabling_a_dependency_is_explicit_and_preserves_the_owners_log() {
    let p = Pilot::new();
    p.ok("one", &["init", "atlas"]);
    let error = p.run("one", &["disable", "hours"], None);
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("billing"));
    p.ok("one", &["remove", "billing"]);
    let status = p.ok("one", &["probe", "hours"]);
    assert!(status["controls"].as_u64().unwrap() > 1);
    let kinds = p.ok("one", &["records"]);
    assert_eq!(kinds.as_array().unwrap().iter().find(|v| v["name"] == "Entry").unwrap()["count"], 4);
}

#[test]
fn deskbar_registration_is_explicit_per_profile_and_never_takes_the_default() {
    let pilot = Pilot::new();
    let root = pilot.0.path();
    let config = root.join(".config");
    std::fs::create_dir_all(&config).unwrap();
    let defaults = config.join("mimeapps.list");
    let original = "[Default Applications]\ntext/plain=olo-stylededit.desktop;\n";
    std::fs::write(&defaults, original).unwrap();
    for name in ["one", "two profiles"] {
        pilot.ok(name, &["init", "blank"]);
    }
    let a = pilot.ok("one", &["register", "notebook"]);
    let b = pilot.ok("two profiles", &["register", "notebook"]);
    assert_ne!(a["desktop"], b["desktop"]);
    let one = Path::new(a["path"].as_str().unwrap());
    let two = Path::new(b["path"].as_str().unwrap());
    assert!(olo_xdg::desktop_entry::parse_file(two).is_none());
    olo_xdg::experimental::set_otalk_enabled(true);
    let file = olo_xdg::desktop_entry::parse_file(two).unwrap();
    olo_xdg::experimental::set_otalk_enabled(false);
    assert!(olo_xdg::desktop_entry::parse_file(two).is_none());
    assert!(one.is_file() && two.is_file());
    assert_eq!(file.exec_words()[2], root.join("two profiles").to_str().unwrap());
    assert_eq!(file.name, "Research Notebook");
    assert!(file.takes_files() && file.mime_types.contains(&"text/plain".into()));
    assert_eq!(file.startup_wm_class.as_deref(), b["desktop"].as_str());
    assert_eq!(file.id, b["desktop"]);
    // Tracker must be able to pass a pair to Compare and distinguish a
    // layered Paint document from the PNG that Paint can also import.
    for (id, names) in [
        ("compare", &["paths.txt", "a.png", "review.olocompare"][..]),
        ("paint", &["layers.olopaint", "a.png", "photo.jpg", "art.webp"]),
        ("draw", &["shapes.olodraw", "icon.svg"]),
        ("tables", &["orders.csv", "work.olotables", "april.xlsx", "weeks.ods"]),
        ("recorder", &["voice.wav", "take.olorec", "mix.flac", "words.mp3"]),
        ("databases", &["Library.sqlite", "Library.sqlite3"]),
        ("fontbook", &["Face.ttf", "Family.ttc"]),
    ] {
        pilot.ok(id, &["demo", id, "--no-open"]);
        let registration = pilot.ok(id, &["register", id]);
        olo_xdg::experimental::set_otalk_enabled(true);
        let entry = olo_xdg::desktop_entry::parse_file(Path::new(registration["path"].as_str().unwrap())).unwrap();
        assert!(entry.takes_files());
        // Tracker expands the registered launcher before the app passes
        // the same path to an already open window.
        use std::os::unix::ffi::OsStrExt;
        for bytes in [b"100% #1\n\xff".as_slice(), b"literal%20space "] {
            let path = root.join(std::ffi::OsStr::from_bytes(bytes));
            let launch = olo_xdg::open::command_line(&entry, &olo_xdg::open::Target::Path(path.clone())).unwrap();
            let argument = launch.last().unwrap().to_str().expect("the launcher takes text arguments");
            let first = olo_kit::instance::argument_path(argument).unwrap();
            assert_eq!(first, path, "{id}");
            let next = olo_kit::instance::file_argument(&first);
            assert_eq!(olo_kit::instance::argument_path(&next).unwrap(), path, "{id}");
        }
        olo_xdg::experimental::set_otalk_enabled(false);
        assert!(olo_xdg::open::command_line(&entry, &olo_xdg::open::Target::Path(root.join(names[0]))).is_none());
        for name in names {
            assert!(entry.mime_types.contains(&olo_xdg::mime::from_name(name).unwrap()), "{name}");
        }
    }
    pilot.ok("one", &["disable", "notebook"]);
    assert!(!one.exists() && two.is_file());
    assert!(!pilot.run("one", &["register", "notebook"], None).status.success());
    pilot.ok("one", &["enable", "notebook"]);
    assert!(!one.exists());
    assert_eq!(pilot.ok("one", &["register", "notebook"]), a);
    pilot.ok("one", &["remove", "notebook"]);
    assert!(!one.exists() && two.is_file());
    std::fs::write(two, "Personal shortcut").unwrap();
    for cmd in ["unregister", "register"] {
        assert!(!pilot.run("two profiles", &[cmd, "notebook"], None).status.success());
        assert_eq!(std::fs::read_to_string(two).unwrap(), "Personal shortcut");
    }
    assert_eq!(std::fs::read_to_string(defaults).unwrap(), original);
}

#[test]
fn duplicate_and_repair_never_remove_the_source_or_start_a_copy() {
    let p = Pilot::new();
    p.ok("atlas", &["init", "atlas"]);
    p.ok("atlas", &["samples", "samples"]);
    let initial = p.ok("atlas", &["layer", "hours", "add", "samples/layers/weekly-totals.otalk"]);
    let plan = p.ok("atlas", &["plan-layer", "hours", r#"{"edit":"duplicate","layer":"weekly-totals","id":"personal","name":"My grouping"}"#]);
    assert_eq!(plan["disabled"], json!(["personal"]));
    assert_eq!(p.ok("atlas", &["status", "hours"])["revision"], initial["revision"]);
    let copy = p.ok("atlas", &["layer", "hours", "duplicate", "weekly-totals", "personal", "My grouping"]);
    assert_eq!(copy["disabled"], json!(["personal"]));
    let renamed = p.ok("atlas", &["layer", "hours", "rename", "personal", "By customer"]);
    assert_eq!(renamed["disabled"], json!(["personal"]));
    let saved = p.ok("atlas", &["export-layer", "hours", "personal", "copy.pack"]);
    let object = saved["sha256"].as_str().unwrap();
    let damaged = p.0.path().join("atlas/hours/objects").join(object);
    std::fs::write(&damaged, b"lost text").unwrap();
    let report = p.ok("atlas", &["diagnose", "hours"]);
    assert_eq!(report["active_compiles"], false);
    assert_eq!(report["base_compiles"], true);
    assert!(!report.to_string().contains("lost text"));
    assert!(report["report"]["failures"].to_string().contains(object));
    let repaired = p.ok("atlas", &["repair", "hours"]);
    assert_eq!(repaired["disabled"], json!(["weekly-totals"]));
    assert_eq!(std::fs::read(damaged).unwrap(), b"lost text");
    assert!(p.0.path().join("atlas/hours/layers/personal.otalk").is_file());
    assert!(p.ok("atlas", &["probe", "hours"])["controls"].as_u64().unwrap() > 1);
}
