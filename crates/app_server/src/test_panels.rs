//! Two DSI outputs in an isolated app_server. No session hardware.
#[path = "../../../tools/dev/test_dir.rs"]
pub(crate) mod test_dir;

use std::{
    ffi::OsStr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    process::Command,
    sync::{Mutex, mpsc},
    time::Duration,
};

use smithay::{
    input::keyboard::LedState,
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_server::{Display, protocol::wl_surface::WlSurface},
    },
    utils::Transform,
};

use crate::{desktop::OutputGlobal, state::{AnvilState, Backend}};

/// For a wait within a test: it ends, and says what for, before the test's
/// process is ended ([`isolated_with_env`]).
pub(crate) const HANG_GUARD: Duration = Duration::from_secs(60);
const PROCESS_GUARD: Duration = Duration::from_secs(75);
const CASE_ENV: &str = "OLO_TEST_PANEL_CASE";
pub(crate) const WIDTH: i32 = 640;
pub(crate) const HEIGHT: i32 = 480;

/// Hold the next settings read after the file has supplied its bytes.
/// The test can replace it then, as a restore from backup might.
static NEXT_READ: Mutex<Option<mpsc::Sender<mpsc::Sender<()>>>> = Mutex::new(None);

pub(crate) fn hold_settings_read() -> impl FnOnce() -> mpsc::Sender<()> {
    let (tx, rx) = mpsc::channel();
    assert!(NEXT_READ.lock().unwrap().replace(tx).is_none());
    move || rx.recv_timeout(HANG_GUARD).expect("nobody read the settings")
}

pub(crate) fn settings_read() {
    let waiting = NEXT_READ.lock().unwrap().take();
    if let Some(waiting) = waiting {
        let (tx, rx) = mpsc::channel();
        waiting.send(tx).unwrap();
        rx.recv_timeout(HANG_GUARD).expect("the settings read was never released");
    }
}

type ModeCommit = fn(&mut AnvilState<TestBackend>, &Output, Mode, bool) -> bool;

#[derive(Default)]
pub(crate) struct TestBackend {
    pub(crate) off: std::collections::HashSet<String>,
    pub(crate) woken: std::collections::HashSet<String>,
    /// Displays whose picture can't be cleared: switching them off fails.
    pub(crate) cant_switch_off: std::collections::HashSet<String>,
    /// Report an outside connector connected without any output mapped.
    pub(crate) extra_external_connector: bool,
    /// Report VRR support but refuse to enable it, as a driver can.
    pub(crate) refuses_vrr: bool,
    pub(crate) refused_refresh: Option<i32>,
    pub(crate) allow_resolution_change: bool,
    /// The session has the computer's seat (`Backend::has_the_seat`).
    pub(crate) has_the_seat: bool,
    /// A seat running the touch filter, with a pad present or unplugged.
    pub(crate) filtered_pad: Option<olo_palm::Kind>,
    pub(crate) on_mode_commit: Option<ModeCommit>,
    /// Every switch of the displays on (true) or off for idleness.
    pub(crate) displays: Vec<bool>,
    /// Remote Desktop's display, while it is drawn.
    pub(crate) remote: Option<Output>,
    monitors: Vec<Output>,
}

impl Backend for TestBackend {
    // (As udev's: a touchpad's swipes reach windows that take them.)
    const HAS_GESTURES: bool = true;
    fn has_the_seat(&self) -> bool {
        self.has_the_seat
    }
    fn palm_kind(&self) -> Option<olo_palm::Kind> {
        self.filtered_pad
    }
    fn touch_health(&self) -> olo_protocol::TouchHealth {
        let enabled = self.filtered_pad.is_some();
        olo_protocol::TouchHealth { filter: enabled, model: enabled, ..Default::default() }
    }
    /// (A laptop's panels.)
    fn output_local(&self, _: &Output) -> bool {
        true
    }
    fn output_on(&self, output: &Output) -> bool {
        !self.off.contains(&output.name())
    }
    fn external_connector_connected(&self) -> bool {
        self.extra_external_connector
    }
    fn seat_name(&self) -> String {
        "panels".into()
    }
    fn wake(&mut self, outputs: Option<&[Output]>) {
        self.woken.extend(outputs.unwrap_or(&self.monitors).iter().map(Output::name));
    }
    fn set_output_on(&mut self, output: &Output, on: bool) -> bool {
        if on {
            self.off.remove(&output.name());
        } else if self.cant_switch_off.contains(&output.name()) {
            return false;
        } else {
            self.off.insert(output.name());
        }
        true
    }
    fn vrr(&self, _: &Output) -> Option<bool> {
        self.refuses_vrr.then_some(false)
    }
    fn set_mode(&mut self, output: &Output, mode: Mode) -> Result<(), String> {
        if !self.allow_resolution_change && output.current_mode().is_none_or(|was| was.size != mode.size) {
            return Err("This panel only changes refresh rate.".into());
        }
        if self.refused_refresh == Some(mode.refresh) {
            return Err("The panel refused that refresh rate.".into());
        }
        output.change_current_state(Some(mode), None, None, None);
        Ok(())
    }
    fn output_configuration_committed(state: &mut AnvilState<Self>, output: &Output, previous: Mode, was_on: bool) -> bool {
        state.backend_data.on_mode_commit.is_some_and(|commit| commit(state, output, previous, was_on))
    }
    fn test_display(&self, name: &str) -> Result<Output, String> {
        self.monitors.iter().find(|o| o.name() == name).cloned().ok_or_else(|| format!("no test monitor {name}"))
    }
    fn set_displays_on(&mut self, on: bool) {
        self.displays.push(on);
    }
    fn add_remote_output(&mut self, output: &Output) -> Result<(), String> {
        self.remote = Some(output.clone());
        Ok(())
    }
    fn remove_remote_output(&mut self, output: &Output) {
        if self.remote.as_ref() == Some(output) {
            self.remote = None;
        }
    }
    fn reset_buffers(&mut self, _: &Output) {}
    fn early_import(&mut self, _: &WlSurface) {}
    fn update_led_state(&mut self, _: LedState) {}
}

pub(crate) struct Rig {
    events: EventLoop<'static, AnvilState<TestBackend>>,
    pub(crate) state: AnvilState<TestBackend>,
    pub(crate) panels: [Output; 2],
}

/// Wait until no thread has anything left to do to the settings file. (None
/// needs the loop for it.)
pub(crate) fn settled() {
    let since = std::time::Instant::now();
    while !crate::desktop::settings_are_tidy() {
        assert!(since.elapsed() < HANG_GUARD, "a thread is still at the settings file");
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Rig {
    /// Olo, once it has brought an earlier version's settings up to date.
    pub(crate) fn start() -> Self {
        settled();
        let rig = Self::start_at_once();
        settled();
        rig
    }

    pub(crate) fn start_at_once() -> Self {
        let events = EventLoop::try_new().unwrap();
        let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut state = AnvilState::init(Display::new().unwrap(), events.handle(), TestBackend::default(), false, running).expect("test keyboard");
        state.ipc = crate::ipc::init(&events.handle(), "panels").unwrap();
        let panels = std::array::from_fn(|n| {
            let output = Output::new(format!("DSI-{}", n + 1), PhysicalProperties {
                size: (150, 100).into(), subpixel: Subpixel::Unknown, make: "Test".into(), model: format!("Panel {}", n + 1), serial_number: n.to_string(),
            });
            let mode = Mode { size: (WIDTH, HEIGHT).into(), refresh: 60_000 };
            let location = ((n as i32) * WIDTH, 0);
            output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Integer(1)), Some(location.into()));
            output.set_preferred(mode);
            let global = output.create_global::<AnvilState<TestBackend>>(&state.display_handle);
            output.user_data().insert_if_missing(|| OutputGlobal(Some(global).into()));
            state.backend_data.monitors.push(output.clone());
            state.space.map_output(&output, location);
            output
        });
        Self { events, state, panels }
    }

    pub(crate) fn attach(&mut self, name: &str) -> Output {
        self.attach_sized(name, WIDTH, HEIGHT)
    }

    /// A stand-in monitor of its own size, plugged in.
    pub(crate) fn attach_sized(&mut self, name: &str, width: i32, height: i32) -> Output {
        self.attach_as(name, width, height, ("Test", "Monitor", name))
    }

    /// A stand-in monitor that tells this make, model and serial number
    /// ("Unknown" for one that gives no EDID), plugged in.
    pub(crate) fn attach_as(&mut self, name: &str, width: i32, height: i32, (make, model, serial): (&str, &str, &str)) -> Output {
        let output = Output::new(name.into(), PhysicalProperties { size: (300, 200).into(), subpixel: Subpixel::Unknown, make: make.into(), model: model.into(), serial_number: serial.into() });
        let mode = Mode { size: (width, height).into(), refresh: 60_000 };
        output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Integer(1)), None);
        output.set_preferred(mode);
        output.user_data().insert_if_missing(|| OutputGlobal(None.into()));
        self.state.backend_data.monitors.push(output.clone());
        self.state.plug_display(name, true).unwrap();
        output
    }

    /// A connector that comes back will have a new Wayland output.
    pub(crate) fn detach(&mut self, name: &str) {
        self.state.plug_display(name, false).unwrap();
        self.state.backend_data.monitors.retain(|o| o.name() != name);
    }

    /// Stand in for the lock screen. Keep the other end open so the
    /// server never needs to start the installed locker.
    pub(crate) fn locker(&mut self) -> std::os::unix::net::UnixStream {
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let peer = self.state.display_handle.insert_client(server, std::sync::Arc::new(crate::state::ClientState::default())).unwrap();
        self.state.lock.use_test_locker(peer.id());
        client
    }

    /// As a client from before `was` does.
    pub(crate) fn replace_commands(&mut self, commands: Vec<olo_protocol::shortcuts::CommandShortcut>) -> olo_protocol::Reply {
        self.change_commands(None, commands)
    }

    pub(crate) fn change_commands(&mut self, was: Option<Vec<olo_protocol::shortcuts::CommandShortcut>>, commands: Vec<olo_protocol::shortcuts::CommandShortcut>) -> olo_protocol::Reply {
        use std::{io::BufRead, os::fd::AsRawFd};
        let (conn, peer) = crate::ipc::Conn::test_pair();
        if let Some(reply) = self.state.handle_ipc(olo_protocol::Request::SetCommands { commands, was, recorded: Vec::new() }, &conn) {
            return reply;
        }
        self.until("no answer to the commands", |_| ready(peer.as_raw_fd(), 0));
        let mut line = String::new();
        std::io::BufReader::new(peer).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    pub(crate) fn wait_for_commands(&mut self) {
        self.until("nobody knows which commands can be run", |rig| rig.state.runnable_commands.len() == rig.state.commands.len());
    }

    /// Go on until `done`. `never` is what is said where that doesn't come.
    pub(crate) fn until(&mut self, never: &str, mut done: impl FnMut(&mut Rig) -> bool) {
        let since = std::time::Instant::now();
        while !done(self) {
            assert!(since.elapsed() < HANG_GUARD, "{never}");
            self.step();
        }
    }

    pub(crate) fn step(&mut self) {
        self.events.dispatch(Duration::from_millis(5), &mut self.state).unwrap();
        self.state.display_handle.flush_clients().unwrap();
    }
}

pub(crate) fn ready(fd: i32, ms: i32) -> bool {
    let mut fd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // The caller owns the descriptor for the whole wait.
    (unsafe { libc::poll(&mut fd, 1, ms) }) > 0
}

pub(crate) fn isolated(case: &str, test: impl FnOnce()) {
    isolated_with_env::<&str>(case, &[], test);
}

/// Whether this process is the one [`isolated_with_env`] started for `case`,
/// not one that a shell or another test gave the same variable.
fn started_for(case: &str) -> bool {
    let marker = format!("{case}@{}", std::os::unix::process::parent_id());
    std::env::var(CASE_ENV).is_ok_and(|told| told == marker) && std::env::args().skip(1).take(2).eq(["--exact", case])
}

/// Whoever runs the tests may have the marker of one in their environment
/// (from a shell inside a test, a runner that keeps it). The test runs in a
/// process of its own all the same: run in the caller's, it wrote over
/// their settings and their command shortcuts.
#[test]
fn an_inherited_marker_leaves_the_callers_settings_alone() {
    let case = "input_handler::keyboard_layout_tests::shortcuts_recorded_before_stay_on_their_keys";
    let home = test_dir::new("caller.");
    let olo = home.path().join("olo");
    std::fs::create_dir(&olo).unwrap();
    let files = ["app_server.json", "commands.json"].map(|name| olo.join(name));
    for marker in [case.to_owned(), format!("{case}@1")] {
        for file in &files {
            std::fs::write(file, "the caller's").unwrap();
        }
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", case]).env(CASE_ENV, &marker).env("HOME", home.path()).env("XDG_CONFIG_HOME", home.path()).env_remove("OLO_APP_SERVER_SETTINGS");
        assert!(cmd.status().unwrap().success(), "{marker}");
        for file in &files {
            assert_eq!(std::fs::read_to_string(file).unwrap(), "the caller's", "{marker}: {}", file.display());
        }
    }
}

/// `test` in a process of its own, with a home and `env` of its own. The
/// settings file `env` may name is in that process's folder.
pub(crate) fn isolated_with_env<V: AsRef<OsStr>>(case: &str, env: &[(&str, V)], test: impl FnOnce()) {
    if started_for(case) {
        let own = std::env::temp_dir();
        for path in [crate::desktop::config_path(), crate::desktop::commands_path()] {
            assert!(path.starts_with(&own), "{} is not this test's", path.display());
        }
        test();
        return;
    }
    let dirs = test_dir::new("panels.");
    let executable = std::env::current_exe().unwrap();
    let mut cmd = Command::new(executable);
    cmd.args(["--exact", case, "--nocapture", "--include-ignored"]).env_clear().env(CASE_ENV, format!("{case}@{}", std::process::id())).env("TMPDIR", dirs.path());
    for bus in ["DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"] {
        cmd.env(bus, format!("unix:path={}/no-bus", dirs.path().display()));
    }
    cmd.envs(env.iter().map(|(name, value)| (name, value.as_ref())));
    if let Some((name, settings)) = env.iter().find(|(name, _)| *name == "OLO_APP_SERVER_SETTINGS") {
        cmd.env(name, dirs.path().join(settings.as_ref()));
    }
    cmd.env("RUST_LIB_BACKTRACE", "1");
    cmd.env("OLO_DATA", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
    for (var, leaf) in [("HOME", "h"), ("XDG_RUNTIME_DIR", "r"), ("XDG_CONFIG_HOME", "c"), ("XDG_CACHE_HOME", "k"), ("XDG_STATE_HOME", "s"), ("XDG_DATA_HOME", "d")] {
        let path = dirs.path().join(leaf);
        std::fs::create_dir(&path).unwrap();
        cmd.env(var, path);
    }
    let mut child = cmd.spawn().unwrap();
    // Only wait on the process started above. A pidfd becomes readable on exit.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
    assert!(fd >= 0, "open the fixture's pidfd: {}", std::io::Error::last_os_error());
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if !ready(fd.as_raw_fd(), PROCESS_GUARD.as_millis() as i32) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("hit the fixture hang guard in {case}");
    }
    assert!(child.wait().unwrap().success(), "the isolated fixture failed in {case}");
}
