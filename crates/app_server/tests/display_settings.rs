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
