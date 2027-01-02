//! Only an explicit request adds an app to Deskbar. Each profile gets
//! its own entry. Open With can offer it without rewriting mimeapps.list.

use crate::{
    broker,
    profile::{self, Profile},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

pub mod window;

pub fn instance(profile: &Profile, id: &str, safe: bool, private: bool) -> String {
    // Keep the kit's single-instance socket short even for generated IDs.
    let digest = blake3::hash(format!("{}:{id}:{safe}:{private}", profile.key).as_bytes());
    format!("olo.otalk.{}", &digest.to_hex()[..24])
}

fn path(key: &str) -> Result<PathBuf> {
    let home = olo_xdg::user_data_home().context("Set HOME or XDG_DATA_HOME before registering an app.")?;
    Ok(home.join("applications").join(format!("{key}.desktop")))
}

fn quoted(path: &Path) -> Result<String> {
    let s = path.to_str().context("Use a UTF-8 path for the otalk launcher.")?;
    ensure!(
        path.is_absolute() && !s.contains(['%', '\\', '"', '$', '`']) && !s.chars().any(char::is_control),
        "Move the host or profile to a path without control characters, double quotes, percent signs, backslashes, dollar signs or backticks."
    );
    Ok(format!("\"{s}\""))
}

// A running Deskbar may predate the pilot's drawings. Give it the exact
// bundled SVG for these names. Installed Olo icons keep following the theme.
fn launcher_icon(exe: &Path, name: &str) -> String {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return "application".into();
    }
    if name.starts_with("otalk-")
        && crate::art::ICONS.iter().any(|(icon, _)| *icon == name)
        && let Some(root) = exe.parent().and_then(Path::parent)
        && root.is_absolute()
    {
        let svg = root.join("share/olo/icons/svg").join(format!("{name}.svg"));
        if svg.is_file()
            && let Some(path) = svg.to_str()
            && !path.chars().any(char::is_control)
        {
            return path.to_owned();
        }
    }
    name.to_owned()
}

fn entry(p: &Profile, id: &str, key: &str) -> Result<String> {
    let draft = broker::load(p, id, false)?;
    let m = &draft.base.manifest;
    let program = otalk_tools::compile(&p.registry(), &draft)?;
    let files = m.operations.iter().any(|op| op == "open") && program.ons.iter().any(|on| on.event.as_ref() == "open_file");
    let (code, mime) = if let Some((_, types)) = crate::desktop::document(id)
        && crate::desktop::installed_host(p, &draft)?.is_some()
    {
        (" %U", format!("MimeType={types}\n"))
    } else if files {
        (" %u", "MimeType=text/plain;text/markdown;\n".to_owned())
    } else {
        ("", String::new())
    };
    let name = &m.name;
    ensure!(!name.chars().any(char::is_control), "Remove control characters from the app name.");
    let program_path = std::env::current_exe()?;
    let exe = quoted(&program_path)?;
    let icon = window::for_launcher(key, &p.root.join(id), &draft.base)?.value(&program_path);
    let root = quoted(&p.root)?;
    let body = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nGenericName=otalk ({id})\nIcon={icon}\nExec={exe} --profile {root} open {id}{code}\nTerminal=false\nCategories=Utility;\nStartupWMClass={key}\n{mime}X-Olo-Otalk={key}\n"
    );
    Ok(signed(&body))
}

fn signed(body: &str) -> String {
    format!("{body}X-Olo-Otalk-Digest={}\n", blake3::hash(body.as_bytes()))
}

/// A person may have edited the generated launcher or replaced it with a
/// different one. In either case leave the file in place.
fn previous(path: &Path, key: &str) -> Result<Option<String>> {
    match path.symlink_metadata() {
        Ok(info) => ensure!(info.is_file(), "Another entry occupies {}.", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let text = String::from_utf8(profile::read(path, olo_xdg::desktop_entry::LARGEST)?)?;
    if let Some((body, digest)) = text.rsplit_once("X-Olo-Otalk-Digest=")
        && body.ends_with(&format!("X-Olo-Otalk={key}\n"))
        && digest == format!("{}\n", blake3::hash(body.as_bytes()))
    {
        return Ok(Some(text));
    }
    bail!("Another launcher or a manual change occupies {}. Move it before changing registration.", path.display())
}

#[test]
fn only_a_published_editor_keeps_its_file_types_after_a_personal_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = "databases";
    let bundled = otalk_package::Package::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/otalk-examples/history/databases-v1"))?;
    let mut wider = bundled.clone();
    let body = wider.files.get_mut("app.otalk").unwrap();
    *body = str::from_utf8(body)?.replace("width 920", "width 944").into_bytes();
    assert_ne!(wider, bundled);
    for (name, published, edited, accepts) in [("installed", &bundled, &wider, true), ("other", &wider, &bundled, false)] {
        let profile = Profile::new(Some(&temp.path().join(name)))?;
        let registry = profile.registry();
        let initial = registry.propose(published.clone())?;
        otalk_tools::activate(&registry, &initial, "Install a database viewer")?;
        let mut personal = registry.edit(app)?;
        personal.base = edited.clone();
        otalk_tools::activate(&registry, &personal, "Resize the database window")?;
        assert!(registry.installed_base(&personal).is_err());
        let launcher = entry(&profile, app, "olo.databases")?;
        assert_eq!(launcher.contains(" %U"), accepts);
        assert_eq!(launcher.contains("application/vnd.sqlite3"), accepts);
    }
    Ok(())
}

#[test]
fn pilot_launchers_use_the_bundled_drawing_only_for_known_names() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Test pilot");
    let exe = root.join("bin/otalk");
    let icons = root.join("share/olo/icons/svg");
    std::fs::create_dir_all(&icons).unwrap();
    assert_eq!(launcher_icon(&exe, "otalk-hours"), "otalk-hours");
    for stem in ["otalk-hours", "otalk-other", "calendar"] {
        std::fs::write(icons.join(format!("{stem}.svg")), "drawing").unwrap();
    }
    assert_eq!(launcher_icon(&exe, "otalk-hours"), icons.join("otalk-hours.svg").to_str().unwrap());
    assert_eq!(launcher_icon(&exe, "calendar"), "calendar");
    assert_eq!(launcher_icon(&exe, "otalk-other"), "otalk-other");
    for invalid in ["", "otalk-../image", "otalk-hours\nIcon=other", "/etc/image"] {
        assert_eq!(launcher_icon(&exe, invalid), "application");
    }
}

/// The desktop finds the Rex client by this ID when a notification of
/// its is clicked. It works the ID out without this program.
#[test]
fn the_desktop_tells_the_shipped_rex_app_from_every_other_one() -> Result<()> {
    use olo_rex_manage::open::{Client, entry_client};
    let scratch = tempfile::tempdir()?;
    let ran = olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env("XDG_DATA_HOME", scratch.path());
    });
    if ran.is_some() {
        return Ok(());
    }
    let desktop = Profile::new(None)?;
    assert_eq!(entry_client(&instance(&desktop, "rex", false, false)), Some(Client::Otalk));
    let other = Profile::new(Some(&scratch.path().join("other")))?;
    for (profile, id, safe, private) in [(&other, "rex", false, false), (&desktop, "hours", false, false), (&desktop, "rex", true, false), (&desktop, "rex", false, true)] {
        assert_eq!(entry_client(&instance(profile, id, safe, private)), None, "{id} in {}, safe {safe}, private {private}", profile.root.display());
    }
    Ok(())
}

pub fn register(p: &Profile, id: &str, add: bool) -> Result<Value> {
    p.registry().active_path(id)?;
    let guard = p.lock(&format!("launcher-{id}"))?;
    guard.lock()?;
    let key = instance(p, id, false, false);
    let path = path(&key)?;
    let old = previous(&path, &key)?;
    let dir = path.parent().unwrap();
    if add {
        let text = entry(p, id, &key)?;
        if old.is_none() {
            fs::create_dir_all(dir)?;
            profile::export(&path, text.as_bytes())?;
        } else if old.as_deref() != Some(&text) {
            olo_kit::store::write_private(&path, text.as_bytes())?;
            fs::File::open(dir)?.sync_all()?;
        }
    } else if old.is_some() {
        fs::remove_file(&path)?;
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(json!({"app":id,"desktop":key,"registered":add,"path":path}))
}

pub fn deactivate(p: &Profile, id: &str, remove: bool) -> Result<Value> {
    p.registry().active_path(id)?;
    let guard = p.lock(&format!("launcher-{id}"))?;
    guard.lock()?;
    let key = instance(p, id, false, false);
    let target = path(&key)?;
    let exists = previous(&target, &key)?.is_some();
    let state = broker::Broker::acquire(p)?.deactivate(id, remove)?;
    // A disabled app can still have windows open. A removed one has none.
    if remove {
        window::forget(&p.root.join(id));
    }
    if exists {
        fs::remove_file(&target).context("The app is disabled. Run unregister to finish removing its launcher.")?;
        fs::File::open(target.parent().unwrap())?.sync_all()?;
    }
    Ok(state)
}

/// Give the caller an export plan before removal. Exclude personal
/// values and unfinished source from the response.
pub fn removal(p: &Profile, id: &str) -> Result<Value> {
    let registry = p.registry();
    let current = registry.status(id)?;
    ensure!(current.installed, "{id} is already removed.");
    let consumers = registry.consumers(id)?;
    let mut exports = vec![json!(["export", id, format!("{id}.otpack")])];
    for layer in current.layer_sha256.keys() {
        exports.push(json!(["export-layer", id, layer, format!("{id}-{layer}.otpack")]));
    }
    exports.push(json!(["backup", "shared-records.json"]));
    Ok(json!({
        "app": id, "revision": current.revision, "can_remove": consumers.is_empty(), "consumers": consumers,
        "remove": ["launcher", "installation"],
        "keep": ["published source", "personal layers", "settings", "private values", "drafts", "shared records", "history"],
        "exports": exports, "profile": p.root,
        "backup": "Close all windows and copy the profile to keep private values, settings and unsaved work.",
    }))
}
