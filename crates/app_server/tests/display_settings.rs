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

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Instant,
};

use olo_protocol::{Event, EventKind, ImageFormat, Mode, OutputConfig, OutputInfo, Reply, Request, Settings, ThemePreference};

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
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { scale: Some(1.5), ..Default::default() } });
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { sdr_nits: Some(300.0), ..Default::default() } });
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

    let change = |mode: Mode| Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-2".into(), config: OutputConfig { mode: Some(mode), ..Default::default() } };
    let screen = |server: &Server, name: &str| {
        let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
        outputs.into_iter().find(|o| o.name == name).expect("a display")
    };
    let screens = "1280x800,1600x900";
    let first = Mode { width: 1371, height: 823, refresh: 60_000 };
    let fixed = Server::with_screens(screens, &[]);
    assert!(matches!(fixed.ipc().request(&change(first.clone())), Err(ClientError::Server(_))));
    let fast = Mode { width: 1600, height: 900, refresh: 240_000 };
    let Err(ClientError::Server(reason)) = fixed.ipc().request(&change(fast.clone())) else { panic!("expected a refresh rate error") };
    assert!(reason.contains("240 Hz"), "{reason}");
    drop(fixed);

    let server = Server::with_screens(screens, &[("OLO_HEADLESS_RESIZE", "1")]);
    let other = screen(&server, "HEADLESS-1");
    let original = screen(&server, "HEADLESS-2");
    let second = Mode { width: 1743, height: 971, refresh: 120_000 };
    let fractional = Mode { refresh: 143_980, ..second.clone() };
    for mode in [first, fast, fractional, second.clone()] {
        server.ask(change(mode.clone()));
        let now = screen(&server, "HEADLESS-2");
        assert_eq!(now.current_mode.as_ref(), Some(&mode));
        assert_eq!(now.modes.len(), original.modes.len() + 1);
        assert!(now.modes.contains(&mode) && original.modes.iter().all(|preset| now.modes.contains(preset)));
    }
    for (width, height, refresh) in [(0, 900, 60_000), (1600, 239, 60_000), (i32::MAX, 800, 60_000), (5120, 4096, 60_000), (1701, 900, 59_999), (1701, 900, 240_001)] {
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

fn resize(width: i32, height: i32, refresh: i32) -> Request {
    let mode = Some(Mode { width, height, refresh });
    Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { mode, ..Default::default() } }
}

fn screen(server: &Server) -> OutputInfo {
    let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
    outputs.into_iter().next().expect("HEADLESS-1")
}

/// The screen's picture: its width and height, then its pixels.
fn picture(server: &Server) -> Vec<u8> {
    server.display_picture("HEADLESS-1")
}

/// Olo Rescue shows each screen at its preferred size. After it, the
/// viewer's own is back, or the one it asked for meanwhile.
#[test]
#[ignore = "live: headless resolutions and Olo Rescue over app_server IPC"]
fn the_viewers_size_is_back_after_rescue() {
    let server = Server::with_screens("1600x900", &[("OLO_HEADLESS_RESIZE", "1")]);
    // (Its size from the picture: in Rescue, Outputs tells the person's
    // own settings.)
    let shown = || {
        let picture = picture(&server);
        [0, 4].map(|at| i32::from_le_bytes(picture[at..at + 4].try_into().unwrap()))
    };
    // Preferences finds the rates to offer in the list of modes.
    let listed = || {
        let screen = screen(&server);
        screen.modes.contains(screen.current_mode.as_ref().unwrap())
    };
    server.ask(resize(1371, 823, 60_000));
    server.ask(Request::Rescue { on: true });
    assert_eq!(shown(), [1600, 900]);
    assert!(listed(), "Rescue left the viewer's size out of the modes");
    server.ask(Request::Rescue { on: false });
    assert_eq!(shown(), [1371, 823]);

    server.ask(Request::Rescue { on: true });
    server.ask(resize(1743, 971, 60_000));
    assert!(listed(), "Rescue left the size just asked for out of the modes");
    server.ask(Request::Rescue { on: false });
    assert_eq!(shown(), [1743, 971]);
}

/// With no memory for a picture of the new size, the viewer is told so
/// and the screen keeps its size, modes, settings and picture.
#[test]
#[ignore = "live: headless resolutions with no memory left, over app_server IPC"]
fn a_size_there_is_no_memory_for_leaves_the_screen_as_it_was() {
    let server = Server::with_screens("1600x900", &[("OLO_HEADLESS_RESIZE", "1")]);
    server.ask(resize(1371, 823, 60_000));
    let said = || (screen(&server), settings(&server).display);
    let (before, shown) = (said(), picture(&server));

    // The new picture takes 64 MiB. Asking for 128 MiB inside the
    // tighter limit must leave only 32 MiB available.
    let answer = server.with_memory_limit(32, || server.with_memory_limit(128, || server.ipc().request(&resize(4096, 4096, 60_000))));

    assert!(matches!(answer, Err(olo_protocol::ClientError::Server(_))), "answered {answer:?}");
    assert_eq!(said(), before);
    assert!(picture(&server) == shown, "the picture changed");
}

/// A viewer's window dragged by its corner asks for many sizes at once.
/// Each picture is freed as the next takes its place, not all of them
/// after the next frame.
#[test]
#[ignore = "live: a burst of headless resolutions over app_server IPC"]
fn a_burst_of_sizes_does_not_keep_every_picture() {
    let server = Server::with_screens("1600x900", &[("OLO_HEADLESS_RESIZE", "1")]);
    let mut viewer = UnixStream::connect(server.ipc_path()).unwrap();
    viewer.set_read_timeout(Some(server.deadline.saturating_duration_since(Instant::now()))).unwrap();
    let burst: String = (0..32).map(|n| serde_json::to_string(&resize(4096 - n, 4096, 60_000)).unwrap() + "\n").collect();
    let before = server.address_space("VmPeak");
    viewer.write_all(burst.as_bytes()).unwrap();
    let mut answers = BufReader::new(viewer).lines();
    for n in 0..32 {
        let answer = answers.next().unwrap_or_else(|| panic!("the connection closed after {n} answers")).expect("an answer within the hang guard");
        assert!(matches!(serde_json::from_str(&answer), Ok(Reply::Ok)), "answered {answer}");
    }
    assert_eq!(screen(&server).current_mode, Some(Mode { width: 4065, height: 4096, refresh: 60_000 }));
    let grown = (server.address_space("VmPeak") - before) >> 20;
    // (64 MiB each: 2 GiB for them all.)
    assert!(grown < 512, "32 sizes took {grown} MiB at once");
}

/// Battery Saver keeps a built-in display to 60 Hz. A viewer's own size
/// at 120 Hz is drawn at 60 meanwhile, and at 120 again after. (The power
/// modes are the ones a headless app_server simulates.)
#[test]
#[ignore = "live: headless resolutions and power modes over app_server IPC"]
fn battery_saver_caps_the_viewers_size_and_gives_its_rate_back() {
    use olo_protocol::power_mode::Mode::{Balanced, PowerSaver};

    let server = Server::with_screens("1600x900", &[("OLO_HEADLESS_RESIZE", "1"), ("OLO_INTERNAL_OUTPUT", "HEADLESS-1"), ("MALLOC_ARENA_MAX", "1")]);
    let at = |refresh| Some(Mode { width: 3071, height: 2047, refresh });
    server.ask(resize(3071, 2047, 120_000));
    // A refresh change needs no second copy of the 24 MiB target.
    server.with_memory_limit(12, || {
        server.ask(Request::SetPowerMode { mode: PowerSaver });
        assert_eq!(screen(&server).current_mode, at(60_000));
        server.ask(Request::SetPowerMode { mode: Balanced });
        assert_eq!(screen(&server).current_mode, at(120_000));
    });
}

/// A viewer can ask for the new picture in the same IPC batch as the
/// resize. Even the first read must contain the desktop.
#[test]
#[ignore = "live: headless display buffers over app_server IPC"]
fn the_first_picture_after_a_resize_shows_the_desktop() {
    let server = Server::start_with(&[("OLO_HEADLESS_RESIZE", "1")]);
    let path = server.dir.path().join("first.rgba");
    let shot = Request::Screenshot { path: path.to_string_lossy().into_owned(), output: None, window: None, border: true, pointer: false, format: ImageFormat::Rgba, as_shown: true };
    let mut viewer = UnixStream::connect(server.ipc_path()).unwrap();
    viewer.set_read_timeout(Some(server.deadline.saturating_duration_since(Instant::now()))).unwrap();
    let batch = [resize(1372, 824, 60_000), shot].map(|r| serde_json::to_string(&r).unwrap() + "\n").concat();
    viewer.write_all(batch.as_bytes()).unwrap();
    let mut answers = BufReader::new(viewer).lines();
    for _ in 0..2 {
        let reply = answers.next().expect("a reply").unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&reply).unwrap(), Reply::Ok);
    }
    let image = std::fs::read(path).unwrap();
    assert_eq!(image.len(), 8 + 1372 * 824 * 4);
    let [r, g, b] = settings(&server).workspace_color(0);
    assert_eq!(&image[image.len() - 4..], [r, g, b, 255]);
}

#[test]
#[ignore = "live: mirrored headless display over app_server IPC"]
fn a_mirror_draws_its_source_after_changing_size() {
    let server = Server::with_screens("1280x800,1600x900", &[("OLO_HEADLESS_RESIZE", "1")]);
    let source = picture(&server);
    let mode = Some(Mode { width: 1280, height: 800, refresh: 60_000 });
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-2".into(), config: OutputConfig { mode, mirror: Some("HEADLESS-1".into()), ..Default::default() } });
    assert!(server.display_picture("HEADLESS-2") == source, "the mirror and its source differ");
}

#[test]
#[ignore = "live: a headless mirror with its own display signal"]
fn a_mirror_encodes_the_scene_in_its_own_colours() {
    let server = Server::with_screens("1280x800,1280x800", &[("OLO_HEADLESS_COLOR", "p3-hdr")]);
    let signal = |name| {
        let pixels = server.display_picture(name);
        pixels[pixels.len() - 4..].to_vec()
    };
    let check = |hdr| {
        let config = OutputConfig { hdr: Some(hdr), mirror: Some(String::new()), ..Default::default() };
        server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-2".into(), config });
        server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { hdr: Some(!hdr), ..Default::default() } });
        let expected = signal("HEADLESS-2");
        assert_ne!(expected, signal("HEADLESS-1"));
        let config = OutputConfig { mirror: Some("HEADLESS-1".into()), ..Default::default() };
        server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-2".into(), config });
        (expected, signal("HEADLESS-2"))
    };
    let [(hdr, mirrored_hdr), (sdr, mirrored_sdr)] = [check(true), check(false)];
    assert_eq!([mirrored_hdr, mirrored_sdr], [hdr, sdr]);
}

#[test]
#[ignore = "live: memory for a headless SDR mirror of an HDR source"]
fn an_sdr_mirror_needs_no_float_buffer() {
    let server = Server::with_screens("1280x800,3072x2048", &[("OLO_HEADLESS_COLOR", "p3-hdr"), ("MALLOC_ARENA_MAX", "1"), ("MALLOC_MMAP_THRESHOLD_", "131072")]);
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { hdr: Some(true), ..Default::default() } });
    picture(&server);
    let expected = server.display_picture("HEADLESS-2");
    let before = server.address_space("VmSize");
    let config = OutputConfig { mirror: Some("HEADLESS-1".into()), ..Default::default() };
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-2".into(), config });
    let actual = server.display_picture("HEADLESS-2");
    // The mirror's float texture alone would take 48 MiB.
    let grown = server.address_space("VmSize").saturating_sub(before) >> 20;
    assert!(grown < 32, "the SDR mirror kept {grown} extra MiB");
    assert!(actual == expected, "the mirror changed its signal");
}

#[test]
#[ignore = "live: headless frame callbacks on a faster mirror"]
fn only_the_source_runs_its_repaint_hooks() {
    let server = Server::with_screens("1280x800,1280x800", &[("OLO_HEADLESS_RESIZE", "1")]);
    server.ask(resize(1280, 800, 60_000));
    let mode = Some(Mode { width: 1280, height: 800, refresh: 120_000 });
    let config = OutputConfig { mode, mirror: Some("HEADLESS-1".into()), ..Default::default() };
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-2".into(), config });
    let watch = Request::Timings { quiet: true };
    server.request(&watch);
    picture(&server);
    server.display_picture("HEADLESS-2");
    let Reply::Timings { timings } = server.request(&watch) else { panic!("no frame counts") };
    let frames = |name| timings.outputs.iter().find(|o| o.output == name).map_or(0, |o| o.frames);
    let calls = |name| timings.phases.iter().find(|p| p.name == name).map_or(0, |p| p.count);
    assert!(frames("HEADLESS-1") > 0 && frames("HEADLESS-2") > 0, "{:?}", timings.outputs);
    // Only the source asks clients for frames and releases FIFO barriers.
    assert_eq!(calls("pre_repaint"), frames("HEADLESS-1"));
    assert_eq!(calls("post_repaint"), frames("HEADLESS-1"));
}

#[test]
#[ignore = "live: simulated HDR and headless memory limits"]
fn hdr_recovers_when_there_is_room_for_the_blending_buffer_again() {
    let server = Server::start_with(&[("OLO_HEADLESS_RESIZE", "1"), ("OLO_HEADLESS_COLOR", "p3-hdr"), ("MALLOC_ARENA_MAX", "1")]);
    server.ask(Request::ConfigureOutput { mode_preview: None, name: "HEADLESS-1".into(), config: OutputConfig { hdr: Some(true), ..Default::default() } });
    assert_eq!(screen(&server).hdr, Some(true));
    // Count a frame attempt without reading the picture under the limit.
    let frame = || {
        let mut ipc = server.ipc();
        let watch = Request::Timings { quiet: true };
        ipc.request(&watch).unwrap();
        loop {
            let Reply::Timings { timings } = ipc.request(&watch).unwrap() else { panic!("no frame counts") };
            if timings.phases.iter().any(|phase| phase.name == "pre_repaint" && phase.count > 0) {
                break;
            }
        }
    };
    frame();
    let before = picture(&server);
    // 24 MiB for RGBA, another 48 MiB for the HDR pass.
    server.with_memory_limit(36, || {
        server.ask(resize(3072, 2048, 60_000));
        frame();
    });
    let after = picture(&server);
    assert_eq!(after.len(), 8 + 3072 * 2048 * 4);
    assert_eq!(&after[after.len() - 4..], &before[before.len() - 4..]);
}

#[test]
#[ignore = "live: Olo Rescue and headless memory limits"]
fn rescue_does_not_keep_a_mode_that_failed_to_apply() {
    let server = Server::start_with(&[("OLO_HEADLESS_RESIZE", "1")]);
    server.ask(resize(1372, 824, 60_000));
    let before = (screen(&server).current_mode, settings(&server).display);
    server.ask(Request::Rescue { on: true });
    server.ask(resize(4096, 4096, 60_000));
    // Observe the new choice on disk first. Otherwise an earlier save can look like a successful restore.
    let wait_for_display = || {
        let expected = settings(&server).display;
        let path = server.dir.path().join("h/.config/olo/app_server.json");
        loop {
            let saved: Settings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if saved.display == expected {
                break;
            }
            assert!(Instant::now() < server.deadline, "timed out waiting for display settings on disk: {expected:?}");
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
    };
    wait_for_display();
    server.with_memory_limit(32, || server.ask(Request::Rescue { on: false }));
    assert_eq!((screen(&server).current_mode, settings(&server).display), before);
    wait_for_display();

    // A temporary shortage on exit must not erase an earlier choice
    // that worked when it was made.
    server.ask(resize(4096, 4096, 60_000));
    let saved = settings(&server).display;
    server.ask(Request::Rescue { on: true });
    server.with_memory_limit(32, || server.ask(Request::Rescue { on: false }));
    assert_eq!(settings(&server).display, saved);
}

#[test]
#[ignore = "live: Olo Rescue and Battery Saver over app_server IPC"]
fn battery_saver_follows_the_mode_chosen_during_rescue() {
    use olo_protocol::power_mode::Mode::{Balanced, PowerSaver};

    let server = Server::start_with(&[("OLO_HEADLESS_RESIZE", "1"), ("OLO_INTERNAL_OUTPUT", "HEADLESS-1")]);
    server.ask(resize(1372, 824, 120_000));
    server.ask(Request::SetPowerMode { mode: PowerSaver });
    server.ask(Request::Rescue { on: true });
    server.ask(resize(1744, 972, 120_000));
    server.ask(Request::Rescue { on: false });
    let capped = screen(&server).current_mode;
    server.ask(Request::SetPowerMode { mode: Balanced });
    let at = |refresh| Some(Mode { width: 1744, height: 972, refresh });
    assert_eq!([capped, screen(&server).current_mode], [at(60_000), at(120_000)]);
}
