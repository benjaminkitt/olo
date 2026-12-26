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
    collections::HashMap,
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

fn resize(width: i32, height: i32, refresh: i32) -> Request {
    let mode = Some(Mode { width, height, refresh });
    Request::ConfigureOutput { name: "HEADLESS-1".into(), config: OutputConfig { mode, ..Default::default() } }
}

fn screen(server: &Server) -> OutputInfo {
    let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
    outputs.into_iter().next().expect("HEADLESS-1")
}

/// The screen's picture: its width and height, then its pixels.
fn picture(server: &Server) -> Vec<u8> {
    let path = server.dir.path().join("screen.rgba");
    server.ask(Request::Screenshot { path: path.to_string_lossy().into_owned(), output: None, window: None, border: true, pointer: false, format: ImageFormat::Rgba, as_shown: true });
    std::fs::read(path).unwrap()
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

/// app_server's address space in bytes: `VmSize` now, or `VmPeak`, the
/// most it has been.
fn address_space(server: &Server, which: &str) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.pid)).unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix(which)?.strip_prefix(':')).unwrap();
    line.trim().trim_end_matches(" kB").parse::<u64>().unwrap() * 1024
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

    let limit = |most: u64| {
        let limit = libc::rlimit { rlim_cur: most, rlim_max: libc::RLIM_INFINITY };
        // SAFETY: the limit is read during the call, and the process is
        // this test's own.
        let done = unsafe { libc::prlimit(server.pid as i32, libc::RLIMIT_AS, &limit, std::ptr::null_mut()) };
        assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
    };
    // The new picture takes 64 MiB.
    limit(address_space(&server, "VmSize") + (32 << 20));
    let answer = server.ipc().request(&resize(4096, 4096, 60_000));
    limit(libc::RLIM_INFINITY);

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
    let before = address_space(&server, "VmPeak");
    viewer.write_all(burst.as_bytes()).unwrap();
    for reply in BufReader::new(viewer).lines().take(32) {
        let reply = reply.expect("an answer within the hang guard");
        assert!(matches!(serde_json::from_str(&reply), Ok(Reply::Ok)), "answered {reply}");
    }
    let grown = (address_space(&server, "VmPeak") - before) >> 20;
    // (64 MiB each: 2 GiB for them all.)
    assert!(grown < 512, "32 sizes took {grown} MiB at once");
}

/// The computer's power profiles daemon.
struct PowerProfiles(String);

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl PowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> &str {
        &self.0
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, profile: String) {
        self.0 = profile;
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, zbus::zvariant::Value<'static>>> {
        ["power-saver", "balanced"].map(|p| HashMap::from([("Profile".to_owned(), p.into())])).into()
    }
}

/// Battery Saver keeps a built-in display to 60 Hz. A viewer's own size
/// at 120 Hz is drawn at 60 meanwhile, and at 120 again after.
#[test]
#[ignore = "live: headless resolutions and power modes over app_server IPC"]
fn battery_saver_caps_the_viewers_size_and_gives_its_rate_back() {
    use olo_protocol::power_mode::Mode::{Balanced, PowerSaver};

    let dir = test_dir::with_limit("pp.", 100);
    let address = format!("unix:path={}", dir.path().join("bus").display());
    let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
    std::thread::spawn(move || zbus::block_on(bus.run()));
    let name = "org.freedesktop.UPower.PowerProfiles";
    let daemon = zbus::blocking::connection::Builder::address(address.as_str()).unwrap().name(name).unwrap();
    let _daemon = daemon.serve_at("/org/freedesktop/UPower/PowerProfiles", PowerProfiles("balanced".into())).unwrap().build().unwrap();
    let env = [("OLO_HEADLESS_RESIZE", "1"), ("OLO_INTERNAL_OUTPUT", "HEADLESS-1"), ("DBUS_SYSTEM_BUS_ADDRESS", address.as_str())];
    let server = Server::with_screens("1600x900", &env);

    let mut told = server.ipc().into_events_of(&[EventKind::Power, EventKind::Outputs]).unwrap();
    let mut until = |done: &dyn Fn(&Event) -> bool| while !done(&told.next().expect("the events go on").expect("an event within the hang guard")) {};
    let modes = |server: &Server| {
        let Reply::Power { status } = server.request(&Request::PowerStatus) else { panic!("no power status") };
        status.policy.modes
    };
    if modes(&server).is_none() {
        until(&|e| matches!(e, Event::PowerChanged { status } if status.policy.modes.is_some()));
    }
    server.ask(resize(1371, 823, 120_000));
    let at = |refresh| Some(Mode { width: 1371, height: 823, refresh });
    server.ask(Request::SetPowerMode { mode: PowerSaver });
    until(&|e| matches!(e, Event::OutputsChanged { outputs } if outputs[0].current_mode == at(60_000)));
    server.ask(Request::SetPowerMode { mode: Balanced });
    until(&|e| matches!(e, Event::OutputsChanged { outputs } if outputs[0].current_mode == at(120_000)));
}
