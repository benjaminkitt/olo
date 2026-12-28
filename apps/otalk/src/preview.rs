//! Comparison screens use synthetic rows. A separate private preview
//! can show a selection that the user approved for a particular draft.

use crate::{
    broker,
    profile::{self, Profile},
};
use anyhow::{Context, Result, ensure};
use olo_protocol::{Client, Event, EventKind, Placement, Reply, Request};
use olo_screen_pane::screens::{self, LaunchIdentity};
use otalk_check::Fixture;
use otalk_lang::{Inputs, Interface, Program, bindings::Control, library::library};
use otalk_package::{Draft, Effective, MAX_ARCHIVE};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Code {
    source: String,
    ends: usize,
    imports: Vec<Interface>,
}

impl Code {
    fn capture(program: &Program, others: &[Arc<Program>]) -> Result<Self> {
        let imports = program
            .dependencies
            .iter()
            .map(|name| {
                let p = others.iter().find(|p| p.name == *name).context("A required interface is missing.")?;
                Ok(p.interface())
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { source: program.source.to_string(), ends: program.ends, imports })
    }
    fn compile(&self) -> Result<Arc<Program>> {
        let app = self.source.get(..self.ends).context("Invalid source boundary.")?;
        let checks = self.source.get(self.ends.saturating_add(1)..).unwrap_or_default();
        let p = otalk_lang::compile(Inputs { app, checks, others: &self.imports, ..Default::default() }).map_err(|errors| anyhow::anyhow!(errors.show()))?;
        Ok(Arc::new(p))
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    title: String,
    source: Code,
    dependencies: Vec<Code>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets_blake3: Option<String>,
    fixture: Fixture,
}

fn uses_pictures(program: &Program) -> bool {
    // A later view can show a picture even if the opening view has none.
    let elements = &library().elements;
    program.tables.elements.iter().any(|e| matches!(elements[e.element as usize].control, Control::Preview))
}

fn pictures(snapshot: &Snapshot, program: &Program, dir: &Path, side: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    match (snapshot.version, snapshot.assets_blake3.as_deref()) {
        (1, None) => Ok(BTreeMap::new()),
        (2, Some(expected)) if uses_pictures(program) => {
            let bytes = profile::read(&dir.join(format!("{side}.assets")), MAX_ARCHIVE as u64)?;
            ensure!(blake3::hash(&bytes).to_hex().as_str() == expected, "The pictures do not match this comparison. Start Compare again.");
            Effective::read_preview_archive(&bytes)
        }
        _ => anyhow::bail!("Unknown preview version."),
    }
}

fn capture(p: &Profile, draft: &Draft, mut fixture: Fixture, side: &str, dir: &Path) -> Result<Value> {
    let registry = p.registry();
    let (program, dependencies) = otalk_tools::prepare_preview(&registry, draft, &mut fixture)?;
    let resolved = dependencies.iter().map(|dep| Code::capture(dep, &dependencies)).collect::<Result<_>>()?;
    let assets = if uses_pictures(&program) { draft.effective()?.preview_archive()? } else { None };
    let snapshot = Snapshot {
        version: if assets.is_some() { 2 } else { 1 },
        title: format!("{} ({side})", draft.base.manifest.name),
        source: Code::capture(&program, &dependencies)?,
        dependencies: resolved,
        assets_blake3: assets.as_ref().map(|bytes| blake3::hash(bytes).to_hex().to_string()),
        fixture,
    };
    let bytes = serde_json::to_vec(&snapshot)?;
    ensure!(bytes.len() as u64 <= LIMIT, "The preview exceeds 32 MiB.");
    if let Some(assets) = assets {
        profile::export(&dir.join(format!("{side}.assets")), &assets)?;
    }
    profile::export(&dir.join(format!("{side}.json")), &bytes)?;
    let initial = otalk_check::preview_with(program, &snapshot.fixture, &[], &dependencies, Default::default())?;
    Ok(json!({"effects":initial.effects,"controls":initial.view.walk().count()}))
}

#[test]
fn compare_skips_large_assets_that_cannot_appear_in_the_view() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let mut base = otalk_package::Package::create("simple", "Simple", "local")?;
    let name = "assets/blob.bin".to_owned();
    base.manifest.assets.push(name.clone());
    base.files.insert(name, vec![255; otalk_package::MAX_FILE]);
    let draft = profile.registry().propose(base)?;
    capture(&profile, &draft, Fixture::default(), "before", dir.path())?;
    assert!(dir.path().join("before.json").metadata()?.len() < 65536);
    assert!(!dir.path().join("before.assets").exists());
    Ok(())
}

#[test]
fn compare_keeps_a_full_size_picture_out_of_the_json_and_checks_its_archive() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let mut base = otalk_package::Package::create("gallery", "Gallery", "local")?;
    // The first picture appears only after a click.
    let source = str::from_utf8(&base.files["app.otalk"])?.replace("// @anchor buttons", r#"if count > 0 { Preview("assets/art.png", name: "Art") }"#);
    base.files.insert("app.otalk".into(), source.into_bytes());
    // Exercise the binary envelope at the package limit. The kit tests
    // decoding separately with real pixel data.
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(otalk_package::MAX_FILE, 255);
    for (name, bytes) in [("assets/art.png", png.clone()), ("assets/other.bin", png[..16].to_vec()), ("assets/other.png", b"plain text".to_vec())] {
        base.manifest.assets.push(name.into());
        base.files.insert(name.into(), bytes);
    }
    let draft = profile.registry().propose(base)?;
    capture(&profile, &draft, Fixture::default(), "after", dir.path())?;
    let snapshot: Snapshot = serde_json::from_slice(&profile::read(&dir.path().join("after.json"), 65536)?)?;
    let program = snapshot.source.compile()?;
    let files = pictures(&snapshot, &program, dir.path(), "after")?;
    assert_eq!(files.len(), 1);
    assert!(files["assets/art.png"] == png);

    let path = dir.path().join("after.assets");
    let mut bytes = profile::read(&path, MAX_ARCHIVE as u64)?;
    *bytes.last_mut().unwrap() ^= 1;
    assert!(Effective::read_preview_archive(&bytes).is_err());
    assert!(Effective::read_preview_archive(b"incomplete").is_err());
    let mut other = Effective::default();
    other.assets.insert("assets/other.png".into(), png);
    profile::replace(&path, &other.preview_archive()?.unwrap())?;
    assert!(pictures(&snapshot, &program, dir.path(), "after").is_err());
    Ok(())
}

#[test]
fn a_program_without_preview_still_writes_and_reads_the_original_snapshot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let mut base = otalk_package::Package::create("counter", "Counter", "local")?;
    base.manifest.assets.push("assets/icon.png".into());
    base.files.insert("assets/icon.png".into(), b"\x89PNG\r\n\x1a\n".to_vec());
    let draft = profile.registry().propose(base)?;
    capture(&profile, &draft, Fixture::default(), "before", dir.path())?;
    assert!(!dir.path().join("before.assets").exists());
    let snapshot: Snapshot = serde_json::from_slice(&profile::read(&dir.path().join("before.json"), 65536)?)?;
    assert_eq!(snapshot.version, 1);
    let program = snapshot.source.compile()?;
    assert!(pictures(&snapshot, &program, dir.path(), "before")?.is_empty());
    Ok(())
}

fn display_error(error: String) -> anyhow::Error {
    anyhow::anyhow!(error)
}

/// Keep selected records in this process and its restricted worker.
/// The live service, app windows and real file panels are unavailable
/// to the proposal. Closing the preview drops the fixture and effects.
pub fn selected(profile: &Profile, id: &str, draft_id: &str, selection: &Path) -> Result<()> {
    let live = broker::load(profile, id, false)?;
    let base = live.expected.as_deref().context("Open the installed app first.")?;
    let registry = profile.registry();
    let draft = otalk_tools::candidate(&registry, id, draft_id, base)?;
    let bytes = profile::read(selection, 8192)?;
    let mut fixture = crate::context::approved(profile, &live, &draft, &bytes)?;
    let (program, dependencies) = otalk_tools::prepare_preview(&registry, &draft, &mut fixture)?;
    let saved = otalk_tools::candidate(&registry, id, draft_id, base)?;
    ensure!(saved.saved_stamp() == draft.saved_stamp() && saved == draft, "The draft changed. Review the selection again.");
    let title = format!("{} (Private Preview)", live.base.manifest.name);
    let clock = fixture.clock;
    let size = otalk_kit::opening_size(&program);
    let key = format!("olo.otalk.preview.{}", profile.key);
    let preview = otalk_kit::Desktop::new(&key, &title, move || {
        let (runtime, _) = otalk_check::interactive(program.clone(), &fixture, &dependencies)?;
        Ok(runtime)
    })
    .assets(draft.effective()?.assets)
    .preview()
    .private(true)
    .clock(clock)
    .size(size.0, size.1);
    // The approval and its record checks can outlast the compositor.
    crate::reserve_launch()?;
    preview.run();
    Ok(())
}

fn tile(display: &screens::Screen, pids: &[u32]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(15);
    // Subscribe before taking the snapshot so a window that opens between
    // the two requests never leaves the comparison waiting for another event.
    let mut events = Client::connect_to_until(&display.olo_socket, deadline)?.into_events_of(&[EventKind::Windows])?;
    let mut visible = display.windows().map_err(display_error)?;
    loop {
        let placements = pids
            .iter()
            .enumerate()
            .map(|(side, &pid)| {
                let id = visible.iter().find(|w| w.pid == Some(pid as i32))?.id;
                Some(Placement { id, x: side as f32 * 0.5, y: 0., w: 0.5, h: 1. })
            })
            .collect::<Option<Vec<_>>>();
        if let Some(windows) = placements {
            let reply = display.request_timeout(&Request::Arrange { windows }, Duration::from_secs(3)).map_err(display_error)?;
            ensure!(matches!(reply, Reply::Ok), "Could not arrange the comparison windows.");
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "The comparison took too long to open.");
        if let Event::WindowsChanged { windows } = events.next().context("The preview screen closed.")?? {
            visible = windows;
        }
    }
}

pub(crate) fn example(profile: &Profile, id: &str) -> Result<Fixture> {
    let mut fixture = crate::fixture(profile, id)?;
    fixture.width = 680.;
    fixture.height = 640.;
    Ok(fixture)
}

pub fn start(profile: &Profile, id: &str, draft_id: &str) -> Result<Value> {
    let live = broker::load(profile, id, false)?;
    let base = live.expected.as_deref().context("Install the app before previewing a change.")?;
    let draft = otalk_tools::candidate(&profile.registry(), id, draft_id, base)?;
    let fixture = example(profile, id)?;
    let root = profile.root.join(".previews");
    profile::private(&root)?;
    let temp = tempfile::Builder::new().prefix("otalk-").rand_bytes(12).permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(&root)?;
    let name = temp.path().file_name().and_then(|p| p.to_str()).context("The preview needs a name.")?;
    let before = capture(profile, &live, fixture.clone(), "before", temp.path())?;
    let after = capture(profile, &draft, fixture, "after", temp.path())?;
    ensure!(profile.registry().status(id)?.revision == base, "The base changed. Request a fresh comparison.");
    let display = screens::start(name, &screens::Options::default()).map_err(display_error)?;
    let identity = display.launch_identity();
    let open = (|| -> Result<Vec<u32>> {
        profile::export(&temp.path().join("screen.json"), &serde_json::to_vec(&identity)?)?;
        let exe = std::env::current_exe()?.into_os_string().into_string().map_err(|_| anyhow::anyhow!("Move otalk to a UTF-8 path."))?;
        let path = temp.path().to_str().context("Use a UTF-8 path for the profile.")?;
        let pids = ["before", "after"].into_iter().map(|side| display.run(&[exe.clone(), "_preview".into(), path.to_owned(), side.to_owned()]).map_err(display_error)).collect::<Result<Vec<_>>>()?;
        tile(&display, &pids)?;
        Ok(pids)
    })();
    let pids = match open {
        Ok(pids) => pids,
        Err(e) => {
            let _ = screens::stop_if_launch_expected(name, identity, None);
            return Err(e);
        }
    };
    let result = json!({"screen":name,"app":id,"base":base,"draft":draft_id,"processes":pids,
        "before":before,"after":after,"stop":["stop-preview",name]});
    let _ = temp.keep();
    Ok(result)
}

fn identify(dir: &Path) -> Result<LaunchIdentity> {
    Ok(serde_json::from_slice(&profile::read(&dir.join("screen.json"), 4096)?)?)
}

fn folder(profile: &Profile, name: &str) -> Result<PathBuf> {
    ensure!(screens::valid_name(name) && name.starts_with("otalk-"), "Choose a preview screen.");
    let root = profile.root.join(".previews");
    ensure!(root.symlink_metadata()?.is_dir(), "The preview folder is missing.");
    let dir = root.join(name);
    ensure!(dir.symlink_metadata()?.is_dir(), "That preview has no private folder.");
    Ok(dir)
}

pub fn stop(profile: &Profile, name: &str) -> Result<Value> {
    let dir = folder(profile, name)?;
    let identity = identify(&dir)?;
    if let Ok(screen) = screens::get(name) {
        ensure!(screen.launch_identity() == identity, "That name belongs to a different screen.");
        if screen.running() {
            screens::stop_if_launch_expected(name, identity, None).map_err(display_error)?;
        }
    }
    for file in ["before.json", "after.json", "before.assets", "after.assets", "before-effects.json", "after-effects.json", "screen.json"] {
        match std::fs::remove_file(dir.join(file)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
    }
    std::fs::remove_dir(dir)?;
    Ok(json!({"stopped":name}))
}

pub fn effects(profile: &Profile, name: &str) -> Result<Value> {
    let path = folder(profile, name)?;
    let mut result = json!({"screen":name});
    for side in ["before", "after"] {
        let file = path.join(format!("{side}-effects.json"));
        result[side] = if file.try_exists()? { serde_json::from_slice(&profile::read(&file, LIMIT)?)? } else { json!([]) };
    }
    Ok(result)
}

pub fn window(path: &Path, side: &str) -> Result<()> {
    ensure!(matches!(side, "before" | "after"), "Choose a comparison window.");
    let name = path.file_name().and_then(|p| p.to_str()).context("The screen has no name.")?;
    let session = screens::get(name).map_err(display_error)?;
    ensure!(
        session.launch_identity() == identify(path)?
            && session.running()
            && std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| v == session.wayland_display)
            && std::env::var_os("OLO_SOCKET").as_deref() == Some(session.olo_socket.as_os_str()),
        "A preview runs only on the screen it was created for."
    );
    let snapshot: Snapshot = serde_json::from_slice(&profile::read(&path.join(format!("{side}.json")), LIMIT)?)?;
    let program = snapshot.source.compile()?;
    let assets = pictures(&snapshot, &program, path, side)?;
    let dependencies = snapshot.dependencies.iter().map(Code::compile).collect::<Result<Vec<_>>>()?;
    let clock = snapshot.fixture.clock;
    let size = (snapshot.fixture.width as f32, snapshot.fixture.height as f32);
    let file = path.join(format!("{side}-effects.json"));
    let instance = format!("olo.otalk.{name}.{side}");
    otalk_kit::Desktop::new(&instance, &snapshot.title, move || {
        let (runtime, recorder) = otalk_check::interactive(program.clone(), &snapshot.fixture, &dependencies)?;
        let changes = recorder.subscribe();
        let file = file.clone();
        std::thread::spawn(move || {
            for _ in changes {
                if let Ok(bytes) = serde_json::to_vec(&recorder.snapshot())
                    && bytes.len() as u64 <= LIMIT
                {
                    let _ = olo_kit::store::write_private(&file, &bytes);
                }
            }
        });
        Ok(runtime)
    })
    .assets(assets)
    .preview()
    .clock(clock)
    .size(size.0, size.1)
    .run();
    Ok(())
}
