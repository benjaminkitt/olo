//! Comparison screens use synthetic rows. A separate private preview
//! can show a selection that the user approved for a particular draft.

use crate::{
    broker,
    profile::{self, Profile},
};
use anyhow::{Context, Result, ensure};
use olo_protocol::{Client, Event, EventKind, Frame, Placement, Reply, Request, WindowId};
use olo_screen_pane::screens::{self, LaunchIdentity};
use otalk_check::{Fixture, Recorder, StopFlag};
use otalk_lang::{Inputs, Interface, Program, bindings::Control, library::library};
use otalk_package::{Draft, Effective, MAX_ARCHIVE};
use otalk_tools::{
    ReplyExample,
    requests::{CheckedReply, ReviewToken},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    example: Option<ReplyExample>,
}

impl Snapshot {
    fn clock(&self) -> Result<i64> {
        let Some(example) = &self.example else { return Ok(self.fixture.clock) };
        // A checked reply runs on an empty fixture with this side's settings.
        let mut expected = example.fixture()?;
        expected.settings.clone_from(&self.fixture.settings);
        ensure!(expected == self.fixture, "The example data changed. Start Compare again.");
        Ok(example.clock_after(self.fixture.clock))
    }

    fn interactive(&self, program: Arc<Program>, dependencies: &[Arc<Program>], cancel: StopFlag) -> Result<(otalk_sandbox::Runtime, Recorder, Vec<otalk_runtime::InputDraft>)> {
        match &self.example {
            Some(example) => otalk_check::interactive_example_with_effects(program, &self.fixture, &example.steps, dependencies, cancel),
            None => otalk_check::interactive(program, &self.fixture, dependencies).map(|(runtime, recorder)| (runtime, recorder, vec![])),
        }
    }
}

fn uses_pictures(program: &Program) -> bool {
    // A later view can show a picture even if the opening view has none.
    let elements = &library().elements;
    program.tables.elements.iter().any(|e| matches!(elements[e.element as usize].control, Control::Preview))
}

fn pictures(snapshot: &Snapshot, program: &Program, dir: &Path, side: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    match (snapshot.version, snapshot.assets_blake3.as_deref(), snapshot.example.is_some()) {
        (1, None, false) | (3, None, true) => Ok(BTreeMap::new()),
        (2, Some(expected), false) | (3, Some(expected), true) if uses_pictures(program) => {
            let bytes = profile::read(&dir.join(format!("{side}.assets")), MAX_ARCHIVE as u64)?;
            ensure!(blake3::hash(&bytes).to_hex().as_str() == expected, "The pictures do not match this comparison. Start Compare again.");
            Effective::read_preview_archive(&bytes)
        }
        _ => anyhow::bail!("Unknown preview version."),
    }
}

fn capture(p: &Profile, draft: &Draft, mut fixture: Fixture, example: Option<&ReplyExample>, side: &str, dir: &Path, cancel: &StopFlag) -> Result<Value> {
    ensure!(!cancel.load(Ordering::Acquire), "Preview canceled.");
    let registry = p.registry();
    let (program, dependencies) = otalk_tools::prepare_preview(&registry, draft, &mut fixture)?;
    let resolved = dependencies.iter().map(|dep| Code::capture(dep, &dependencies)).collect::<Result<_>>()?;
    let assets = if uses_pictures(&program) { draft.effective()?.preview_archive()? } else { None };
    let snapshot = Snapshot {
        version: if example.is_some() {
            3
        } else if assets.is_some() {
            2
        } else {
            1
        },
        title: format!("{} ({side})", draft.base.manifest.name),
        source: Code::capture(&program, &dependencies)?,
        dependencies: resolved,
        assets_blake3: assets.as_ref().map(|bytes| blake3::hash(bytes).to_hex().to_string()),
        fixture,
        example: example.cloned(),
    };
    // Keep failed steps and any attempt to fill a secret out of the snapshot.
    let initial = match example {
        Some(example) => otalk_check::preview_example_with(program, &snapshot.fixture, &example.steps, &dependencies, cancel.clone())?,
        None => otalk_check::preview_with(program, &snapshot.fixture, &[], &dependencies, cancel.clone())?,
    };
    let bytes = serde_json::to_vec(&snapshot)?;
    ensure!(bytes.len() as u64 <= LIMIT, "The preview exceeds 32 MiB.");
    if let Some(assets) = assets {
        profile::export(&dir.join(format!("{side}.assets")), &assets)?;
    }
    profile::export(&dir.join(format!("{side}.json")), &bytes)?;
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
    capture(&profile, &draft, Fixture::default(), None, "before", dir.path(), &Default::default())?;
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
    capture(&profile, &draft, Fixture::default(), None, "after", dir.path(), &Default::default())?;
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
    capture(&profile, &draft, Fixture::default(), None, "before", dir.path(), &Default::default())?;
    assert!(!dir.path().join("before.assets").exists());
    let snapshot: Snapshot = serde_json::from_slice(&profile::read(&dir.path().join("before.json"), 65536)?)?;
    assert_eq!(snapshot.version, 1);
    let program = snapshot.source.compile()?;
    assert!(pictures(&snapshot, &program, dir.path(), "before")?.is_empty());

    // The old window wrote an effect after its last click. A fresh
    // instance without any effects must clear that history on startup.
    let folder = profile.root.join(".previews/otalk-simple");
    profile::private(&folder)?;
    let file = folder.join("before-effects.json");
    profile::export(&file, br#"[{"op":"notification","text":"Previous run"}]"#)?;
    let (_app, recorder, _) = snapshot.interactive(program, &[], Default::default())?;
    watch_effects(file, recorder)?;
    assert_eq!(effects(&profile, "otalk-simple")?["before"], json!([]));
    Ok(())
}

#[test]
fn both_preview_windows_resume_the_checked_example_and_record_the_next_click() -> Result<()> {
    use otalk_check::{Proposal::Notification, Step};

    let dir = tempfile::tempdir()?;
    let profile = Profile::new(Some(&dir.path().join("profile")))?;
    let example = ReplyExample { width: Some(904), height: Some(596), steps: vec![Step::Click { key: "add".into() }, Step::Advance { millis: 75 }] };
    for side in ["before", "after"] {
        let mut base = otalk_package::Package::create("counter", "Counter", "local")?;
        base.manifest.access.push("notices".into());
        let source = str::from_utf8(&base.files["app.otalk"])?
            .replace("state count", "needs notices because \"Confirm each press.\"\n    state count")
            .replace("// @id increment", "on open { notify(\"Opened\") }\n    // @id increment")
            .replace("count += 1", &format!("count += 1; notify(\"{side} {{count}}\")"))
            .replace("Button(\"Add one\",", "Button(\"Add one\", id: \"add\",");
        base.files.insert("app.otalk".into(), source.into_bytes());
        let draft = profile.registry().propose(base)?;
        let fixture = example.fixture()?;
        let checked = capture(&profile, &draft, fixture.clone(), Some(&example), side, dir.path(), &Default::default())?;
        let snapshot: Snapshot = serde_json::from_slice(&profile::read(&dir.path().join(format!("{side}.json")), LIMIT)?)?;
        let program = snapshot.source.compile()?;
        assert!(pictures(&snapshot, &program, dir.path(), side)?.is_empty());
        assert_eq!(snapshot.clock()?, fixture.clock + 75);
        let (mut app, recorder, _) = snapshot.interactive(program, &[], Default::default())?;
        let updates = recorder.subscribe();
        updates.try_recv()?;
        app.open()?;
        let view = app.render(680., 640.)?;
        assert_eq!(app.state()["count"], 1);
        assert_eq!(json!(recorder.snapshot()), checked["effects"]);
        let add = view.walk().find(|n| n.key == "add").unwrap();
        app.invoke(add.callbacks["press"], &[])?;
        updates.try_recv()?;
        assert_eq!(recorder.snapshot(), [Notification { text: "Opened".into() }, Notification { text: format!("{side} 1") }, Notification { text: format!("{side} 2") }]);
    }
    Ok(())
}

#[test]
fn compare_waits_for_the_configured_edge_even_if_the_windows_would_fit() -> Result<()> {
    use olo_protocol::{Settings, UsableArea, deskbar::Spot};
    use std::{io::Write, net::Shutdown, os::unix::net::UnixStream};
    let full = Frame { x: 0, y: 0, width: 1440, height: 900 };
    let column = Frame { width: 1264, ..full };
    let row = Frame { y: 28, height: 872, ..full };
    let ready = |spot, folded, last: Option<Frame>| -> Result<bool> {
        let mut settings = Settings::default();
        settings.deskbar.place = Some(spot);
        settings.deskbar.folded = folded;
        let (stream, mut server) = UnixStream::pair()?;
        server.set_write_timeout(Some(Duration::from_secs(3)))?;
        let client = Client::from_connected_until(stream, Instant::now() + Duration::from_secs(3))?;
        let room = |area| Reply::Event { event: Event::UsableAreasChanged { areas: vec![UsableArea { output: "HEADLESS-1".into(), area, free: Some(full), desktop_exclusions: vec![] }] } };
        // The subscription sends the initial area before the settings reply.
        for reply in [Reply::Ok, room(full), Reply::Settings { settings }].into_iter().chain(last.map(room)) {
            writeln!(server, "{}", serde_json::to_string(&reply)?)?;
        }
        server.shutdown(Shutdown::Write)?;
        Ok(wait_for_deskbar(client, [full.width, full.height]).is_ok())
    };
    assert!(!ready(Spot::TopRight, false, None)?);
    assert!(ready(Spot::TopRight, false, Some(column))?);
    assert!(ready(Spot::TopRight, true, None)?);
    assert!(!ready(Spot::Top, false, Some(column))?);
    assert!(ready(Spot::Top, false, Some(row))?);
    Ok(())
}

#[test]
fn compare_honors_the_example_viewport_inside_the_work_area() -> Result<()> {
    // Frontmost first. The Deskbar and tiling margins leave this much room.
    let area = Frame { x: 184, y: 8, width: 1248, height: 884 };
    let window = |id| {
        serde_json::from_value(json!({
            "id":id, "app_id":"preview", "title":"Example", "workspace":0, "minimized":false, "focused":false,
            "frame":{"x":0,"y":0,"width":620,"height":884}, "content":{"x":5,"y":26,"width":610,"height":853}, "least":[330,207]
        }))
    };
    for (width, height, expected, stacked) in
        [(360, 520, (360, 520), false), (904, 207, (904, 207), true), (1180, 360, (1180, 360), true), (1238, 385, (1238, 385), true), (1, 1, (320, 150), false), (16384, 16384, (614, 827), false)]
    {
        let fixture = Fixture { width: width.into(), height: height.into(), ..Fixture::default() };
        let mut placed = Vec::new();
        arrange([7, 9], Some(example_size(&fixture)), |request| match request {
            Request::Arrangement => Ok(Reply::Arrangement { output: "preview".into(), area, windows: vec![window(9)?, window(7)?] }),
            Request::Place { id, frame } => {
                placed.push((id, frame));
                Ok(Reply::Ok)
            }
            _ => anyhow::bail!("Unexpected request."),
        })?;
        let [(7, before), (9, after)] = placed.as_slice() else { anyhow::bail!("Missing comparison windows.") };
        for frame in [before, after] {
            assert_eq!((frame.width - 10, frame.height - 31 - olo_kit::menu::BAR_HEIGHT as i32), expected);
            assert!(frame.x >= area.x && frame.x + frame.width <= area.x + area.width);
            assert!(frame.y >= area.y && frame.y + frame.height <= area.y + area.height);
        }
        if stacked {
            let x = area.x + (area.width - before.width) / 2;
            assert_eq!((before.x, after.x), (x, x));
            assert!(before.y + before.height <= after.y);
        } else {
            assert!(before.x + before.width <= after.x);
        }
    }
    arrange([7, 9], None, |request| {
        let Request::Arrange { windows } = request else { anyhow::bail!("Expected two tiles.") };
        assert_eq!(windows, [Placement { id: 7, x: 0., y: 0., w: 0.5, h: 1. }, Placement { id: 9, x: 0.5, y: 0., w: 0.5, h: 1. }]);
        Ok(Reply::Ok)
    })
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

// The example describes the OTalk view. The kit also draws a menu in the client area.
fn example_size(fixture: &Fixture) -> [i32; 2] {
    [fixture.width as i32, fixture.height as i32 + olo_kit::menu::BAR_HEIGHT as i32]
}

fn arrange(ids: [WindowId; 2], size: Option<[i32; 2]>, mut request: impl FnMut(Request) -> Result<Reply>) -> Result<()> {
    let halves = || Request::Arrange { windows: ids.into_iter().enumerate().map(|(side, id)| Placement { id, x: side as f32 * 0.5, y: 0., w: 0.5, h: 1. }).collect() };
    let Some([width, height]) = size else {
        ensure!(matches!(request(halves())?, Reply::Ok), "Could not tile the comparison windows.");
        return Ok(());
    };
    let Reply::Arrangement { area, windows, .. } = request(Request::Arrangement)? else {
        anyhow::bail!("Could not measure the comparison screen.");
    };
    // Arrange leaves Focus mode, which would hide one of the two windows.
    if windows.iter().any(|w| ids.contains(&w.id) && w.covered) {
        ensure!(matches!(request(halves())?, Reply::Ok), "Could not show both comparison windows.");
    }
    let mut trim = [[0; 2]; 2];
    let (mut min_w, mut min_h) = (1, 1);
    for (id, extra) in ids.into_iter().zip(&mut trim) {
        let window = windows.iter().find(|w| w.id == id).context("A comparison window closed.")?;
        let (Some(frame), Some(content), Some([w, h])) = (window.frame, window.content, window.least) else {
            anyhow::bail!("Could not measure a comparison window.");
        };
        *extra = [frame.width - content.width, frame.height - content.height];
        min_w = min_w.max(w - extra[0]);
        min_h = min_h.max(h - extra[1]);
    }

    // Give both versions the same viewport. Prefer side by side when both
    // layouts preserve as much of the example. Narrow the gap if necessary.
    let [[left_w, left_h], [right_w, right_h]] = trim;
    let across = ((area.width - left_w - right_w) / 2, area.height - left_h.max(right_h), false);
    let down = (area.width - left_w.max(right_w), (area.height - left_h - right_h) / 2, true);
    let (w, h, stacked) = [across, down]
        .into_iter()
        .filter(|&(w, h, _)| w >= min_w && h >= min_h)
        .map(|(w, h, stacked)| (width.clamp(min_w, w), height.clamp(min_h, h), stacked))
        .max_by_key(|&(w, h, stacked)| (w * (h - olo_kit::menu::BAR_HEIGHT as i32), !stacked))
        .context("The comparison screen has too little room for two windows.")?;
    let gap = olo_protocol::TilingSettings::default().gap as i32;
    let offsets = |span: i32, wanted: i32, first: i32, second: i32, shared: bool| {
        if shared {
            let edge = (span - 2 * wanted - first - second - gap).max(0) / 2;
            [edge, span - edge - wanted - second]
        } else {
            [(span - wanted - first) / 2, (span - wanted - second) / 2]
        }
    };
    let x = offsets(area.width, w, left_w, right_w, !stacked);
    let y = offsets(area.height, h, left_h, right_h, stacked);
    for (i, id) in ids.into_iter().enumerate() {
        let [dw, dh] = trim[i];
        let frame = Frame { x: area.x + x[i], y: area.y + y[i], width: w + dw, height: h + dh };
        ensure!(matches!(request(Request::Place { id, frame })?, Reply::Ok), "Could not place a comparison window.");
    }
    Ok(())
}

// A screen without a shell has no reservation to wait for. The nested
// session lists its services even before Deskbar has a layer surface.
fn expects_deskbar(display: &screens::Screen, deadline: Instant) -> Result<bool> {
    use olo_protocol::{
        UnixDeadlineStream,
        services::{self, Ask, Said, State},
    };
    use std::io::{BufReader, ErrorKind, Read, Write};
    let runtime = display.olo_socket.parent().context("The comparison has no runtime folder.")?;
    let path = services::socket_path(runtime, &display.wayland_display);
    let mut session = match UnixDeadlineStream::connect_until(&path, deadline) {
        Ok(session) => session,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    writeln!(session, "{}", serde_json::to_string(&Ask::List)?)?;
    match serde_json::from_reader(BufReader::new(session.take(256 * 1024)))? {
        Said::Services { services } => Ok(services.iter().any(|s| s.program == "olo-deskbar" && (s.state == State::Running || s.retry_pending))),
        Said::Error { message } => anyhow::bail!(message),
    }
}

// Place makes floating windows. If Deskbar arrives afterwards only
// the window overlapping its corner moves. Its layer can exist before
// its first buffer reserves the column. Subscribe for the actual area.
fn wait_for_deskbar(mut client: Client, [width, height]: [i32; 2]) -> Result<()> {
    use olo_protocol::deskbar::Spot;
    client.subscribe_to(&[EventKind::UsableAreas, EventKind::Settings])?;
    client.send(&Request::GetSettings)?;
    let (mut room, mut bar) = (None, None);
    loop {
        match client.read()? {
            Reply::Event { event: Event::UsableAreasChanged { areas } } => room = areas.into_iter().next(),
            Reply::Settings { settings } | Reply::Event { event: Event::SettingsChanged { settings } } => bar = Some(settings.deskbar),
            Reply::Error { message } => anyhow::bail!(message),
            _ => continue,
        }
        let (Some(room), Some(bar)) = (&room, &bar) else { continue };
        let a = room.area;
        let ready = match bar.spot() {
            Spot::Top => a.y > 0,
            Spot::Bottom => a.y + a.height < height,
            Spot::TopLeft | Spot::BottomLeft => a.x > 0,
            Spot::TopRight if bar.is_folded() => a.width == width,
            Spot::TopRight | Spot::BottomRight => a.x + a.width < width,
        };
        if ready {
            return Ok(());
        }
    }
}

fn tile(display: &screens::Screen, pids: [u32; 2], size: Option<[i32; 2]>, deadline: Instant) -> Result<()> {
    // Subscribe before taking the snapshot so a window that opens between
    // the two requests never leaves the comparison waiting for another event.
    let mut events = Client::connect_to_until(&display.olo_socket, deadline)?.into_events_of(&[EventKind::Windows])?;
    let mut visible = display.windows().map_err(display_error)?;
    loop {
        // The first buffer establishes the tab, borders and minimum size.
        let ids = pids.map(|pid| visible.iter().find(|w| w.pid == Some(pid as i32) && !w.unplaced).map(|w| w.id));
        if let [Some(before), Some(after)] = ids {
            return arrange([before, after], size, |request| display.request_timeout(&request, Duration::from_secs(3)).map_err(display_error));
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
    start_with_review(profile, id, draft_id, None, Default::default())
}

pub(super) fn start_with_review(profile: &Profile, id: &str, draft_id: &str, review: Option<(&CheckedReply, &ReviewToken)>, cancel: StopFlag) -> Result<Value> {
    let live = broker::load(profile, id, false)?;
    let base = live.expected.as_deref().context("Install the app before previewing a change.")?;
    let draft = otalk_tools::candidate(&profile.registry(), id, draft_id, base)?;
    let client = otalk_tools::Client::new(&profile.root);
    let guard = review.map(|(reply, token)| client.preview_guard(&draft, reply, token)).transpose()?;
    let replay = review.and_then(|(reply, _)| reply.example.as_ref());
    let fixture = if let Some(steps) = replay { steps.fixture()? } else { example(profile, id)? };
    let size = replay.map(|_| example_size(&fixture));
    let root = profile.root.join(".previews");
    profile::private(&root)?;
    let temp = tempfile::Builder::new().prefix("otalk-").rand_bytes(12).permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(&root)?;
    let name = temp.path().file_name().and_then(|p| p.to_str()).context("The preview needs a name.")?;
    let before = capture(profile, &live, fixture.clone(), replay, "before", temp.path(), &cancel)?;
    let after = capture(profile, &draft, fixture, replay, "after", temp.path(), &cancel)?;
    if let Some(verify) = &guard {
        verify()?;
    } else {
        ensure!(profile.registry().status(id)?.revision == base, "The base changed. Request a fresh comparison.");
    }
    ensure!(!cancel.load(Ordering::Acquire), "Preview canceled.");
    let display = screens::start(name, &screens::Options::default()).map_err(display_error)?;
    let identity = display.launch_identity();
    let open = (|| -> Result<[u32; 2]> {
        ensure!(!cancel.load(Ordering::Acquire), "Preview canceled.");
        profile::export(&temp.path().join("screen.json"), &serde_json::to_vec(&identity)?)?;
        let exe = std::env::current_exe()?.into_os_string().into_string().map_err(|_| anyhow::anyhow!("Move otalk to a UTF-8 path."))?;
        let path = temp.path().to_str().context("Use a UTF-8 path for the profile.")?;
        let launch = |side: &str| display.run(&[exe.clone(), "_preview".into(), path.to_owned(), side.to_owned()]).map_err(display_error);
        let deadline = Instant::now() + Duration::from_secs(15);
        if size.is_some() && expects_deskbar(&display, deadline)? {
            let client = Client::connect_to_until(&display.olo_socket, deadline)?;
            wait_for_deskbar(client, [display.width, display.height]).context("Deskbar did not report the comparison area.")?;
            ensure!(!cancel.load(Ordering::Acquire), "Preview canceled.");
        }
        let pids = [launch("before")?, launch("after")?];
        tile(&display, pids, size, deadline)?;
        if let Some(verify) = &guard {
            verify()?;
        }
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
    if let Some(screen) = screens::get_if_running(name).map_err(display_error)? {
        ensure!(screen.launch_identity() == identity, "That name belongs to a different screen.");
        screens::stop_if_launch_expected(name, identity, None).map_err(display_error)?;
    } else {
        // Keep the snapshots if the original session outlived its descriptor.
        let presence = screens::screen_session_presence_in(&screens::dir(), identity.pid, name, None);
        ensure!(presence == screens::SessionPresence::Gone, "The preview session could not be verified.");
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

fn watch_effects(file: PathBuf, recorder: Recorder) -> Result<()> {
    let changes = recorder.subscribe();
    // No input can reach this VM until the builder returns. Replace the
    // old history even if this run starts with no proposed changes.
    let publish = changes.try_recv().is_ok() || file.try_exists()?;
    let save = move || -> Result<()> {
        let bytes = serde_json::to_vec(&recorder.snapshot())?;
        ensure!(bytes.len() as u64 <= LIMIT, "The preview effects exceed 32 MiB.");
        Ok(olo_kit::store::write_private(&file, &bytes)?)
    };
    if publish {
        save()?;
    }
    std::thread::spawn(move || {
        for _ in changes {
            if let Err(error) = save() {
                eprintln!("Couldn’t save preview effects. {error}");
            }
        }
    });
    Ok(())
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
    let clock = snapshot.clock()?;
    // A large synthetic example must not allocate an equally large first buffer.
    let size = if snapshot.example.is_some() {
        let [width, height] = example_size(&snapshot.fixture);
        (width.min(session.width) as f32, height.min(session.height) as f32)
    } else {
        (snapshot.fixture.width as f32, snapshot.fixture.height as f32)
    };
    let file = path.join(format!("{side}-effects.json"));
    let instance = format!("olo.otalk.{name}.{side}");
    let title = snapshot.title.clone();
    otalk_kit::Desktop::comparison(&instance, &title, move |stop| {
        let (runtime, recorder, drafts) = snapshot.interactive(program.clone(), &dependencies, stop)?;
        watch_effects(file.clone(), recorder)?;
        Ok((runtime, drafts))
    })
    .assets(assets)
    .clock(clock)
    .size(size.0, size.1)
    .run();
    Ok(())
}
