//! A display's settings changed on their own (ConfigureOutput, from
//! Preferences' Display) reach every client's copy of the settings.
//! Preferences keeps a whole copy and sends all of it back with its next
//! change, so a copy that never heard of a new scale put the old one
//! back: a display set to 150% went back to 100% at the next click on
//! Dark in Appearance (found in QA, 2026-12-18).

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

#[allow(dead_code)] // (Its Wayland pump: this test speaks only to app_server.)
mod headless;
use headless::Server;

use olo_protocol::{Event, EventKind, OutputConfig, Reply, Request, Settings, ThemePreference};

/// (The harness's Wayland pump is for a client's state: this test has
/// no Wayland client.)
struct Client;

fn settings(server: &Server) -> Settings {
    let Reply::Settings { settings } = server.request(&Request::GetSettings) else { panic!("no settings") };
    settings
}

/// A new scale is told to every client as SettingsChanged, and a copy
/// that has it, sent back with another setting changed, keeps the scale.
/// A change of SDR's white alone sends no SettingsChanged (the HDR slider
/// sends one a step).
#[test]
#[ignore = "live: display settings over headless app_server IPC"]
fn a_displays_scale_reaches_every_copy_of_the_settings() {
    let server = Server::start();
    let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
    let key = outputs.iter().find(|o| o.name == "HEADLESS-1").expect("HEADLESS-1").key.clone();
    let scale = |s: &Settings| s.display.scale_for(&key, "HEADLESS-1");
    assert_eq!(settings(&server).appearance.theme, ThemePreference::Light);
    let mut told = server.ipc().into_events_of(&[EventKind::Settings]).expect("settings events");

    // (Headless screens start at 2×.)
    server.ask(Request::ConfigureOutput { name: "HEADLESS-1".into(), config: OutputConfig { scale: Some(1.5), ..Default::default() } });
    server.ask(Request::ConfigureOutput { name: "HEADLESS-1".into(), config: OutputConfig { sdr_nits: Some(300.0), ..Default::default() } });
    // Another client's change, from a copy it has just read: what it tells
    // marks the end of what the two changes before it told.
    let mut marker = settings(&server);
    marker.appearance.theme = ThemePreference::Dark;
    server.ask(Request::SetSettings { settings: marker });
    let mut before = Vec::new();
    loop {
        match told.next().expect("the events go on").expect("an event within the hang guard") {
            Event::SettingsChanged { settings } if settings.appearance.theme == ThemePreference::Dark => break,
            Event::SettingsChanged { settings } => before.push(settings),
            _ => {}
        }
    }
    let sdr_nits = |s: &Settings| s.display.config(&key, "HEADLESS-1").and_then(|c| c.sdr_nits);
    let told_white: Vec<_> = before.iter().filter_map(sdr_nits).collect();
    assert!(told_white.is_empty(), "a change of SDR's white alone sent SettingsChanged: {told_white:?}");
    let Some(mut copy) = before.into_iter().rev().find(|s| scale(s) == 1.5) else { panic!("no copy of the settings heard of the new scale") };

    // Preferences' next change, from its copy: Light in Appearance.
    copy.appearance.theme = ThemePreference::Light;
    server.ask(Request::SetSettings { settings: copy });
    let now = settings(&server);
    assert_eq!((now.appearance.theme, scale(&now)), (ThemePreference::Light, 1.5));
    let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
    assert_eq!(outputs.iter().find(|o| o.name == "HEADLESS-1").expect("HEADLESS-1").scale, 1.5);
}

/// A viewer can follow its window through many sizes without adding all
/// of them to Preferences. The next screenshot has the new pixel size.
#[test]
#[ignore = "live: changing headless resolutions over app_server IPC"]
fn only_the_current_viewer_size_joins_the_headless_modes() {
    use olo_protocol::{ClientError, ImageFormat, Mode};

    let change = |mode: Mode| Request::ConfigureOutput { name: "HEADLESS-2".into(), config: OutputConfig { mode: Some(mode), ..Default::default() } };
    let screen = |server: &Server, name: &str| {
        let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
        outputs.into_iter().find(|o| o.name == name).expect("a display")
    };
    let screens = "1280x800,1600x900";
    let first = Mode { width: 1371, height: 823, refresh: 60_000 };
    let fixed = Server::with_screens(screens, &[]);
    assert!(matches!(fixed.ipc().request(&change(first.clone())), Err(ClientError::Server(_))));
    drop(fixed);

    let server = Server::with_screens(screens, &[("OLO_HEADLESS_RESIZE", "1")]);
    let other = screen(&server, "HEADLESS-1");
    let original = screen(&server, "HEADLESS-2");
    let second = Mode { width: 1743, height: 971, refresh: 120_000 };
    for mode in [first, second.clone()] {
        server.ask(change(mode.clone()));
        let now = screen(&server, "HEADLESS-2");
        assert_eq!(now.current_mode.as_ref(), Some(&mode));
        assert_eq!(now.modes.len(), original.modes.len() + 1);
        assert!(now.modes.contains(&mode) && original.modes.iter().all(|preset| now.modes.contains(preset)));
    }
    for (width, height, refresh) in [(0, 900, 60_000), (1600, 239, 60_000), (i32::MAX, 800, 60_000), (5120, 4096, 60_000), (1701, 900, 75_000)] {
        assert!(matches!(server.ipc().request(&change(Mode { width, height, refresh })), Err(ClientError::Server(_))));
    }
    assert_eq!(screen(&server, "HEADLESS-2").current_mode, Some(second.clone()));
    let path = server.dir.path().join("viewer.rgba");
    server.ask(Request::Screenshot {
        path: path.to_string_lossy().into_owned(),
        output: Some("HEADLESS-2".into()),
        window: None,
        border: true,
        pointer: false,
        format: ImageFormat::Rgba,
        as_shown: true,
    });
    let pixels = std::fs::read(path).unwrap();
    assert_eq!(&pixels[..8], &[second.width.to_le_bytes(), second.height.to_le_bytes()].concat());
    assert_eq!(pixels.len(), 8 + (second.width * second.height * 4) as usize);

    server.ask(change(original.current_mode.unwrap()));
    assert_eq!(screen(&server, "HEADLESS-2").modes, original.modes);
    let unchanged = screen(&server, "HEADLESS-1");
    assert_eq!((unchanged.current_mode, unchanged.modes), (other.current_mode, other.modes));
}
