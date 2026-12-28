//! Every command runs in its own process. No desktop or remote peer is needed.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Home(TempDir);

impl Home {
    fn new() -> Result<Self> {
        Ok(Self(tempfile::Builder::new().prefix("otalk-share-").tempdir_in("/var/tmp")?))
    }

    fn call(&self, profile: &Path, args: &[&str], input: Option<Value>, ok: bool) -> Result<Value> {
        let root = self.0.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_otalk"))
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_RUNTIME_DIR", root)
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REX_AGENTS_DIR", root.join("unused"))
            .arg("--profile")
            .arg(profile)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(body) = input {
            writeln!(child.stdin.take().unwrap(), "{body}")?;
        }
        let result = child.wait_with_output()?;
        assert_eq!(result.status.success(), ok, "{args:?} {}", String::from_utf8_lossy(&result.stderr));
        Ok(serde_json::from_slice(if ok { &result.stdout } else { &result.stderr })?)
    }

    fn ok(&self, args: &[&str]) -> Result<Value> {
        self.call(&self.0.path().join("local"), args, None, true)
    }

    fn fail(&self, args: &[&str]) -> Result<String> {
        let result = self.call(&self.0.path().join("local"), args, None, false)?;
        Ok(result["error"].as_str().context("Missing rejection reason")?.to_owned())
    }
}

#[test]
fn inspecting_a_packed_app_lists_the_exact_files_without_installing_or_running_it() -> Result<()> {
    let home = Home::new()?;
    home.ok(&["create", "Notes", "sample", "src"])?;
    let source = home.0.path().join("src");
    let main = source.join("app.otalk");
    let app = fs::read_to_string(&main)?.replace("state count = 0", "needs notices because \"Announce each addition.\"\n    state count = 0");
    fs::write(main, &app)?;
    let extra = r#"needs clipboard because "Copy the selected text.""#;
    fs::write(source.join("requests.otalk"), extra)?;
    let manifest = source.join("manifest.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&manifest)?)?;
    data["assets"] = json!(["assets/chart.bin"]);
    fs::create_dir(source.join("assets"))?;
    let chart = [0xff, 1, 2];
    fs::write(source.join("assets/chart.bin"), chart)?;
    fs::write(manifest, serde_json::to_vec(&data)?)?;
    let packed = home.ok(&["pack", "src", "notes.pack"])?;
    let preview = home.ok(&["send-preview", "notes.pack"])?;
    assert_eq!(preview["inspection"], packed);
    assert_eq!(preview["executed"], false);
    assert_eq!(preview["grants"], json!([]));
    assert_eq!(preview["source"]["app.otalk"], app);
    assert!(preview["declared_needs"].to_string().contains("notices"));
    assert_eq!(preview["declared_needs"][1], extra);
    assert_eq!(preview["assets"][0]["blake3"], blake3::hash(&chart).to_hex().as_str());
    assert_eq!(preview["example"]["included"], false);
    assert_eq!(home.ok(&["list"])?, json!([]));
    assert!(!home.0.path().join("local/.records").exists());
    assert!(home.fail(&["try-package", "notes.pack", "wrong"])?.contains("digest"));
    fs::write(source.join("app.otalk"), "app Broken {")?;
    home.ok(&["pack", "src", "broken.pack"])?;
    let warned = home.ok(&["send-preview", "broken.pack"])?;
    assert!(warned["caution"].is_string());
    assert_eq!(warned["source"]["app.otalk"], "app Broken {");
    assert!(warned["declared_needs"].is_null());
    assert_eq!(warned["executed"], false);
    let path = home.0.path().join("notes.pack");
    let mut bytes = fs::read(&path)?;
    bytes[10] ^= 1;
    fs::write(&path, bytes)?;
    home.fail(&["send-preview", "notes.pack"])?;
    assert_eq!(home.ok(&["list"])?, json!([]));
    Ok(())
}

#[test]
fn a_copy_beside_the_installed_app_has_its_own_profile_and_no_inherited_grants() -> Result<()> {
    let home = Home::new()?;
    home.ok(&["init", "atlas"])?;
    let initial = home.ok(&["status", "hours"])?;
    let records = home.ok(&["records"])?;
    let app = home.ok(&["export", "hours", "hours.pack"])?;
    let digest = app["sha256"].as_str().unwrap();
    let preview = home.ok(&["send-preview", "hours.pack"])?;
    assert_eq!(preview["example"]["synthetic"], true);
    assert!(!preview.to_string().contains("Pier plan"));
    let trial = home.ok(&["try-package", "hours.pack", digest])?;
    let path = Path::new(trial["profile"].as_str().unwrap());
    assert_eq!(path, home.0.path().join("local/.trials").join(digest));
    assert_eq!(trial["app"], "hours");
    assert!(trial["preview"]["view"].to_string().contains("Juniper"));
    assert!(!trial.to_string().contains("Pier plan"));
    let duplicate = home.fail(&["try-package", "hours.pack", digest])?;
    assert!(duplicate.contains("already exists"));
    assert!(duplicate.contains(path.to_str().unwrap()));
    assert_eq!(home.call(path, &["status", "hours"], None, true)?["revision"], trial["revision"]);
    home.call(path, &["probe", "hours"], None, true)?;
    for kind in home.call(path, &["records"], None, true)?.as_array().unwrap() {
        assert_eq!(kind["readers"], json!([]));
        assert_eq!(kind["writers"], json!([]));
        assert_eq!(kind["count"], 0);
    }
    assert_eq!(initial, home.ok(&["status", "hours"])?);
    assert_eq!(records, home.ok(&["records"])?);
    Ok(())
}

#[test]
fn a_feature_can_activate_only_its_own_reviewed_draft_and_base() -> Result<()> {
    let home = Home::new()?;
    home.ok(&["init", "atlas"])?;
    home.ok(&["samples", "samples"])?;
    let first = home.ok(&["status", "hours"])?;
    let records = home.ok(&["records"])?;
    let packed = home.ok(&["pack-layer", "samples/layers/weekly-totals.otalk", "weekly.pack"])?;
    let hash = packed["sha256"].as_str().unwrap();
    home.fail(&["adopt-feature", "billing", "weekly.pack", hash])?;
    let prepare = ["adopt-feature", "hours", "weekly.pack", hash];
    let pending = home.ok(&prepare)?;
    assert_eq!(pending["applied"], false);
    assert_eq!(first, home.ok(&["status", "hours"])?);
    assert_eq!(records, home.ok(&["records"])?);
    let request = json!({"version":1,"id":"separate","op":"batch","app":"hours","base":first["revision"],
        "edits":[{"edit":"replace","path":"app.otalk","old":"title \"Hours\"","new":"title \"Other\""}]});
    let other = home.call(&home.0.path().join("local"), &["client"], Some(request), true)?;
    assert_eq!(other["ok"], true);
    let other_id = other["result"]["draft"].as_str().context("Missing unrelated draft")?;
    let base = pending["base"].as_str().unwrap();
    let draft = pending["draft"].as_str().unwrap();
    home.fail(&["apply-feature", "hours", other_id, base])?;
    assert_eq!(home.ok(&["status", "hours"])?, first);
    home.ok(&["layer", "hours", "add", "samples/layers/entry-count.otalk"])?;
    home.fail(&["apply-feature", "hours", draft, base])?;
    let reviewed = home.ok(&prepare)?;
    let apply = ["apply-feature", "hours", reviewed["draft"].as_str().unwrap(), reviewed["base"].as_str().unwrap()];
    let active = home.ok(&apply)?;
    assert_eq!(active["layers"], json!(["entry-count", "weekly-totals"]));
    assert_eq!(active["name"], "Hours");
    home.fail(&apply)?;
    home.fail(&prepare)?;
    let rule = home.ok(&["export-rule", "hours", "hours.week.totals", "rule.pack"])?;
    assert_eq!(home.ok(&["send-preview", "rule.pack"])?["inspection"], rule);
    assert_eq!(home.ok(&["status", "hours"])?, active);
    Ok(())
}

fn record_files(home: &Home) -> Result<std::collections::BTreeMap<String, blake3::Hash>> {
    let mut files = std::collections::BTreeMap::new();
    let folder = home.0.path().join("local/.records");
    // A short-lived probe can exit before its owner checkpoints the WAL.
    let owner = fs::File::open(folder.join("writer.lock"))?;
    owner.lock_shared()?;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.insert(entry.file_name().to_string_lossy().into_owned(), blake3::hash(&fs::read(entry.path())?));
        }
    }
    Ok(files)
}

#[test]
fn trials_resolve_local_fields_without_using_any_records_or_grants() -> Result<()> {
    let home = Home::new()?;
    home.ok(&["init", "atlas"])?;
    let before = home.ok(&["list"])?;
    let packed = home.ok(&["export", "billing", "billing.pack"])?;
    let files = record_files(&home)?;
    let trial = home.ok(&["try-package", "billing.pack", packed["sha256"].as_str().unwrap()])?;
    assert_eq!(files, record_files(&home)?);
    assert_eq!(before, home.ok(&["list"])?);
    let plan = &trial["preflight"];
    let charge = &plan["kinds"]["Charge"];
    assert_eq!(charge["collection"], "Entry");
    assert_eq!(charge["resolution"], "lens");
    assert!(charge["source_schema"].is_string() && charge["target_schema"].is_string());
    assert_eq!(plan["kinds"]["Project"]["resolution"], "direct");
    assert!(plan["kinds"].get("Note").is_none());
    let read = &plan["permissions"][1];
    assert_eq!(read["number"], 2);
    assert_eq!(read["operation"], "read Charge");
    assert_eq!(read["source"], "read Entry");
    assert_eq!(read["fields"], json!(["deleted", "end", "project", "start"]));
    assert_eq!(plan["permissions"][2]["fields"], json!(["deleted", "end", "start"]));
    assert_eq!(trial["grants"], json!([]));
    assert!(!trial.to_string().contains("Pier plan"));
    assert_eq!(trial["access"][2], trial["profile"]);
    assert_eq!(trial["access"][3], "access");
    assert_eq!(trial["access"][4], "billing");
    Ok(())
}

#[test]
fn a_kind_with_an_incompatible_namesake_stays_separate() -> Result<()> {
    let home = Home::new()?;
    home.ok(&["init", "atlas"])?;
    let pack = chart_package("tides", "Tides", "Entry", "start: Text")?.pack(home.0.path().join("tides.pack"))?;
    let args = ["try-package", "tides.pack", pack.sha256.as_str()];
    let files = record_files(&home)?;
    let trial = home.ok(&args)?;
    assert_eq!(files, record_files(&home)?);
    let kind = &trial["preflight"]["kinds"]["Entry"];
    assert_eq!(kind["resolution"], "separate");
    assert_eq!(kind["collection"], "Tides.Entry");
    assert_eq!(trial["preflight"]["permissions"][0]["source"], "read Tides.Entry");
    let fresh = home.0.path().join("empty");
    let other = home.call(&fresh, &args, None, true)?;
    assert_eq!(other["preflight"]["kinds"]["Entry"]["resolution"], "new");
    assert!(!fresh.join(".records").exists());
    assert_eq!(home.ok(&["status", "hours"])?["enabled"], true);
    Ok(())
}

fn chart_package(id: &str, title: &str, kind: &str, fields: &str) -> Result<otalk_package::Package> {
    let mut package = otalk_package::Package::create(id, title, "test")?;
    let source = str::from_utf8(&package.files["app.otalk"])?
        .replace("// @anchor buttons", &format!("Text(\"{{{kind}.all().count}}\")\n            // @anchor buttons"))
        .replace("state count", &format!("needs {kind} read because \"Show the chart.\"\n    state count"));
    package.files.insert("app.otalk".into(), format!("{source}\nkind {kind} {{ {fields} }}\n").into_bytes());
    package.manifest.access.push(format!("{kind} read"));
    Ok(package)
}

#[test]
fn applying_an_adopted_feature_requires_the_same_underlying_schema() -> Result<()> {
    let home = Home::new()?;
    let root = home.0.path();
    let provide = |id: &str, name: &str, fields: &str| -> Result<()> {
        let path = format!("{id}.pack");
        chart_package(id, name, "Chart", fields)?.pack(root.join(&path))?;
        home.ok(&["install", &path])?;
        home.ok(&["probe", id])?;
        Ok(())
    };
    provide("tides", "Tides", "name: Text")?;
    let base = home.ok(&["status", "tides"])?;
    let caption = otalk_package::Layer::parse(
        r#"// @layer {"id":"caption","app":"tides","origin":"sample","name":"New caption","version":1,"host":[1,1],"base":[1,1],"access":["Chart read"]}
// @after buttons
Text("{Chart.all().count}", name: "Caption")
"#,
    )?;
    let pack = caption.pack(root.join("caption.pack"))?;
    let adopt = ["adopt-feature", "tides", "caption.pack", &pack.sha256];
    let files = record_files(&home)?;
    let pending = home.ok(&adopt)?;
    assert_eq!(record_files(&home)?, files);
    assert_eq!(pending["grants"], json!([]));
    assert_eq!(pending["access_after_apply"][2], root.join("local").to_str().unwrap());
    let plan = &pending["preflight"];
    assert_eq!(plan["kinds"]["Chart"]["resolution"], "direct");
    assert_eq!(plan["permissions"][0]["layer"], "");
    assert_eq!(plan["permissions"][1]["layer"], "caption");
    assert_eq!(plan["permissions"][1]["number"], 1);
    assert_eq!(plan["permissions"][1]["fields"], json!(["name"]));
    let apply = |review: &Value, ok| -> Result<Value> {
        let args = ["apply-feature", "tides", review["draft"].as_str().unwrap(), review["base"].as_str().unwrap()];
        home.call(&root.join("local"), &args, None, ok)
    };
    // Another local app can extend the shared schema while the same
    // source revision is still installed in Tides.
    provide("overlay", "Overlay", "name: Text, caption: Text?")?;
    let before = record_files(&home)?;
    assert!(apply(&pending, false)?["error"].as_str().unwrap().contains("adopt-feature"));
    assert_eq!(home.ok(&["status", "tides"])?, base);
    assert_eq!(record_files(&home)?, before);
    let fresh = home.ok(&adopt)?;
    assert_ne!(fresh["preflight"]["kinds"]["Chart"]["source_schema"], plan["kinds"]["Chart"]["source_schema"]);
    assert_eq!(apply(&fresh, true)?["layers"], json!(["caption"]));
    home.ok(&["probe", "tides"])?;
    let result = home.ok(&["records"])?;
    assert_eq!(result[0]["readers"], json!([]));
    assert_eq!(result[0]["writers"], json!([]));
    Ok(())
}
