//! Exercise the service against a private PipeWire and WirePlumber graph.

#[path = "../../../tools/dev/test_dir.rs"]
#[allow(dead_code)]
mod test_dir;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use olo_protocol::voice::{NODE, State};
use pipewire as pw;
use pw::properties::properties;
use pw::spa::{self, utils::Direction};

const VOICE: &str = env!("CARGO_BIN_EXE_olo-voice");

#[test]
fn a_non_utf8_setting_is_a_usage_error_and_changes_nothing() {
    use std::os::unix::ffi::OsStrExt;

    let sandbox = Sandbox::new("calls");
    let settings = sandbox.path().join("voice-settings.json");
    let before = fs::read(&settings).unwrap();
    let output = sandbox.command(VOICE).args(["--set", "mode=recording"]).arg(OsStr::from_bytes(b"noise=\xff")).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(fs::read(settings).unwrap(), before);
}

#[test]
fn status_distinguishes_a_failed_noise_model_from_the_saved_setting() {
    let sandbox = Sandbox::with(serde_json::json!({"noise": "moderate"}));
    let state = sandbox.path().join("olo-voice.json");
    for unavailable in [true, false] {
        let mut report = serde_json::json!({"pid": std::process::id(), "running": true});
        // Earlier services didn't have this field.
        if unavailable {
            report["noise_unavailable"] = true.into();
        }
        fs::write(&state, report.to_string()).unwrap();
        let status = sandbox.command(VOICE).env("OLO_LANGUAGE", "de").arg("--status").output().unwrap();
        assert!(status.status.success());
        assert_eq!(String::from_utf8(status.stdout).unwrap().contains("Noise suppression is unavailable"), unavailable);
        let output = sandbox.command(VOICE).args(["--status", "--json"]).output().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["state"]["noise_unavailable"], unavailable);
        assert_eq!(json["settings"]["noise"], "moderate");
    }
}

const MIC: &str = "olo_voice.microphone";
const ECHO: &str = "olo_voice.echo_reference";
/// Ends a test that is broken, and judges nothing. (A busy disk can hold up
/// the service and the sound server for several seconds.)
const HANG_GUARD: Duration = Duration::from_secs(60);
/// How long the service waits for a mute when asked to quit, its own
/// `QUIT_WITHIN`.
const QUIT_WITHIN: Duration = Duration::from_millis(2500);
const PIPEWIRE: &str = r#"
context.properties = { core.daemon = true core.name = pipewire-0 default.clock.rate = 48000 }
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-loopback args = {
        node.description = "Test Microphone"
        capture.props = { node.name = talk media.class = Audio/Sink audio.position = [ MONO ] priority.session = 5 }
        playback.props = { node.name = mic media.class = Audio/Source audio.position = [ MONO ] }
    } }
]
context.objects = [
    { factory = metadata args = { metadata.name = default } }
    { factory = spa-node-factory
      args = { factory.name = support.node.driver node.name = Dummy-Driver priority.driver = 20000 } }
    { factory = adapter args = { factory.name = support.null-audio-sink node.name = speakers
      media.class = Audio/Sink audio.position = [ MONO ] priority.session = 1000 } }
]
"#;
const WIREPLUMBER: &str = r#"
wireplumber.profiles = {
  main = {
    monitor.alsa = disabled
    monitor.alsa-midi = disabled
    monitor.bluez = disabled
    monitor.bluez-midi = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
    support.reserve-device = disabled
    support.logind = disabled
    support.mpris = disabled
    support.portal-permissionstore = disabled
    script.client.access-portal = disabled
  }
}
"#;

struct Process(Child);

impl Process {
    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the PID belongs to this unreaped child process.
        assert_eq!(unsafe { libc::kill(self.0.id() as libc::pid_t, signal) }, 0);
    }

    /// Waits until the service has read `signal`, which it was sent. It is
    /// blocked in every thread, and pending until then.
    fn taken(&self, signal: libc::c_int) {
        wait_for("the service to read its signal", || {
            let status = fs::read_to_string(format!("/proc/{}/status", self.0.id())).unwrap();
            let pending = status.lines().find_map(|line| line.strip_prefix("ShdPnd:")).unwrap();
            u64::from_str_radix(pending.trim(), 16).unwrap() & (1 << (signal - 1)) == 0
        });
    }

    /// Stopped until what this gives back is dropped: a test that fails
    /// meanwhile leaves no stopped process behind.
    fn paused(&self) -> Paused<'_> {
        self.pause();
        Paused(self)
    }

    fn pause(&self) {
        self.signal(libc::SIGSTOP);
        wait_for("the private process to stop", || {
            // SAFETY: waitid reads the status of our child. WNOWAIT leaves
            // the child for Child::wait to reap.
            unsafe {
                let mut status: libc::siginfo_t = std::mem::zeroed();
                let result = libc::waitid(libc::P_PID, self.0.id(), &mut status, libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT);
                assert_eq!(result, 0, "waitid: {}", std::io::Error::last_os_error());
                status.si_pid() == self.0.id() as libc::pid_t
            }
        });
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Paused<'a>(&'a Process);

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        // SAFETY: the PID belongs to this unreaped child process.
        unsafe { libc::kill(self.0.0.id() as libc::pid_t, libc::SIGCONT) };
    }
}

struct Sandbox(tempfile::TempDir);

impl Sandbox {
    fn new(mode: &str) -> Self {
        Self::with(serde_json::json!({"mode": mode, "echo_cancellation": true, "noise": "off", "normalize": false}))
    }

    fn with(settings: serde_json::Value) -> Self {
        let dir = test_dir::with_limit("voice-", 83);
        let path = dir.path();
        let config = path.join("wireplumber/wireplumber.conf.d");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("test.conf"), WIREPLUMBER).unwrap();
        fs::write(path.join("pipewire.conf"), PIPEWIRE).unwrap();
        fs::write(path.join("voice-settings.json"), settings.to_string()).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn command(&self, name: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new(name);
        let path = self.path();
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", path)
            .env("XDG_RUNTIME_DIR", path)
            .env("XDG_CONFIG_HOME", path)
            .env("XDG_STATE_HOME", path)
            .env("XDG_DATA_HOME", path)
            .env("PIPEWIRE_RUNTIME_DIR", path)
            .env("PULSE_RUNTIME_PATH", path.join("pulse"))
            .env("PULSE_SERVER", format!("unix:{}/pulse/native", path.display()))
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/no-bus", path.display()))
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-bus", path.display()))
            .env("OLO_VOICE_DIR", path)
            .stdin(Stdio::null());
        cmd
    }

    fn server(&self) -> (Process, Process, Process) {
        let pipewire = Process(self.command("pipewire").arg("-c").arg(self.path().join("pipewire.conf")).spawn().expect("start private PipeWire"));
        wait_for("the private PipeWire socket", || UnixStream::connect(self.path().join("pipewire-0")).is_ok());
        let wireplumber = Process(self.command("wireplumber").spawn().expect("start private WirePlumber"));
        (self.pulse(), wireplumber, pipewire)
    }

    fn pulse_socket(&self) -> PathBuf {
        self.path().join("pulse/native")
    }

    fn pulse(&self) -> Process {
        let pulse = Process(self.command("pipewire-pulse").spawn().expect("start private PipeWire Pulse server"));
        wait_for("the private Pulse socket", || UnixStream::connect(self.pulse_socket()).is_ok());
        pulse
    }

    /// The Pulse server gone, and the service's device watcher held at
    /// its next connection: the service has no device list while what
    /// this gives back is kept.
    fn lose_pulse(&self, pulse: Process) -> (UnixListener, UnixStream) {
        drop(pulse);
        let socket = self.pulse_socket();
        if socket.exists() {
            fs::remove_file(&socket).unwrap();
        }
        let gate = UnixListener::bind(&socket).unwrap();
        gate.set_nonblocking(true).unwrap();
        let mut reconnect = None;
        // (The watcher reports the loss before it reconnects.)
        wait_for("the device watcher to retry its connection", || {
            reconnect = gate.accept().ok().map(|(stream, _)| stream);
            reconnect.is_some()
        });
        (gate, reconnect.unwrap())
    }

    /// `olo-voice --set`, as Preferences and the Deskbar change a setting.
    fn set(&self, setting: &str) {
        assert!(run(self.command(VOICE).args(["--set", setting])).status.success(), "olo-voice --set {setting}");
    }

    /// The microphone's boost, written as Preferences writes it.
    fn boost(&self, microphone: &str, db: f32) {
        let new = self.path().join("voice-boost.json.new");
        fs::write(&new, serde_json::json!({"by_microphone": {microphone: db}}).to_string()).unwrap();
        fs::rename(new, self.path().join("voice-boost.json")).unwrap();
    }

    fn voice(&self) -> Process {
        self.voice_from(Path::new(VOICE))
    }

    /// The service run from a copy of its program, which an upgrade can
    /// replace.
    fn voice_from(&self, program: &Path) -> Process {
        Process(self.command(program).arg("--service").spawn().expect("start the voice service"))
    }

    /// The same, with its log kept for [`Self::not_upgraded`].
    fn voice_logged(&self, program: &Path) -> Process {
        let log = fs::File::create(self.path().join("log")).unwrap();
        Process(self.command(program).arg("--service").stderr(log).spawn().expect("start the voice service"))
    }

    /// Waits until the service has said for the `nth` time that the new
    /// version could not be started. Its signals are held back again by
    /// then. (The mark that it waits goes before it tries, and a change of
    /// the settings would wake it.)
    fn not_upgraded(&self, nth: usize) {
        wait_for("the service to go on, the new version not started", || String::from_utf8_lossy(&fs::read(self.path().join("log")).unwrap()).matches("couldn't start the new version").count() == nth);
    }

    /// The program in the sandbox, `from` in its place as an upgrade puts
    /// it there: a new file with the same name.
    fn program(&self, from: &Path) -> PathBuf {
        let (program, new) = (self.path().join("olo-voice"), self.path().join("olo-voice.new"));
        fs::copy(from, &new).unwrap();
        fs::rename(&new, &program).unwrap();
        program
    }

    /// `script` as a program to put there.
    fn script(&self, script: &str) -> PathBuf {
        let path = self.path().join("script");
        fs::OpenOptions::new().write(true).create_new(true).mode(0o755).open(&path).unwrap().write_all(script.as_bytes()).unwrap();
        path
    }

    /// The service as an upgrade starts it, handed the names of the
    /// microphones whose mute is not settled. While the last one could not
    /// read the file, that is `unread`, with the microphones it had decided
    /// for since.
    fn voice_handed(&self, names: &[&str], unread: Option<&[&str]>) -> Process {
        let handed = serde_json::json!([names, unread]).to_string();
        Process(self.command(VOICE).arg("--service").env("OLO_VOICE_UNSETTLED_MUTES", handed).spawn().expect("start the voice service"))
    }

    /// The names the service keeps for the one that starts next.
    fn kept_names(&self) -> PathBuf {
        self.path().join("olo-voice-mutes.json")
    }

    /// Those in that file, if it is there.
    fn names(&self) -> Option<Vec<String>> {
        match fs::read(self.kept_names()) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).unwrap()),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => panic!("the names kept: {e}"),
        }
    }

    /// `names` in that file, in place of what is there.
    fn keep(&self, names: &[&str]) {
        fs::rename(self.prepared(names), self.kept_names()).unwrap();
    }

    /// `names` in a file beside that one, `names.new`.
    fn prepared(&self, names: &[&str]) -> PathBuf {
        let new = self.path().join("names.new");
        fs::write(&new, serde_json::json!(names).to_string()).unwrap();
        new
    }

    /// In its place one that cannot be read, by root neither: a link to
    /// itself. It can be removed or replaced like any other.
    fn keep_unreadable(&self) {
        std::os::unix::fs::symlink("olo-voice-mutes.json", self.kept_names()).unwrap();
    }

    /// Whether that is still there.
    fn unreadable(&self) -> bool {
        fs::symlink_metadata(self.kept_names()).is_ok_and(|file| file.is_symlink())
    }

    fn status(&self) -> State {
        fs::read(self.path().join("olo-voice.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    /// The service's connections from now on, passed on to the server by
    /// the test, which can cut the device watcher's.
    fn watcher(&self) -> Watcher {
        let (socket, server) = (self.pulse_socket(), self.path().join("pulse/server"));
        fs::rename(&socket, &server).unwrap();
        let gate = UnixListener::bind(&socket).unwrap();
        // (The same socket as a stream, which has a `shutdown`.)
        let end = UnixStream::from(OwnedFd::from(gate.try_clone().unwrap()));
        let following = Arc::<Mutex<Following>>::default();
        let passing = std::thread::spawn({
            let following = following.clone();
            move || {
                std::thread::scope(|calls| {
                    let following = &*following;
                    for call in gate.incoming() {
                        let (Ok(call), Ok(server)) = (call, UnixStream::connect(&server)) else { return };
                        calls.spawn(move || follow(call, server, following));
                    }
                });
            }
        });
        Watcher { following, gate: end, passing: Some(passing) }
    }

    /// The calls the service makes of the Pulse server from now on, each a
    /// connection of its own, brought to the test in the server's place.
    /// The connections made before stay with the server: the device
    /// watcher's two, so the service keeps its device list.
    fn pulse_calls(&self) -> Calls {
        let (socket, aside) = (self.pulse_socket(), self.path().join("pulse/aside"));
        fs::rename(&socket, &aside).unwrap();
        let gate = UnixListener::bind(&socket).unwrap();
        gate.set_nonblocking(true).unwrap();
        Calls { gate, socket, aside }
    }

    /// `wpctl` on the private graph. Its limit is the hang guard
    /// ([`run`]), which only ends a broken run. It was two seconds, and
    /// beside other builds (a load of 130 to 156 on 64 processors) 15 calls
    /// of 370 took longer, some before `wpctl` had printed its first line:
    /// the test that asks most of it failed 1 run in 11.
    fn wpctl(&self, args: &[&str]) -> Output {
        run(self.command("wpctl").args(args))
    }

    fn default_source(&self) -> Option<String> {
        let out = self.wpctl(&["inspect", "@DEFAULT_AUDIO_SOURCE@"]);
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).lines().find_map(|line| line.trim().trim_start_matches("* ").strip_prefix("node.name = ").map(|name| name.trim_matches('"').to_owned()))
    }

    /// Waits until the default source is the one last asked for: the Pulse
    /// server answers a write before WirePlumber has acted on it.
    fn default_settled(&self) {
        wait_for("the default source to be the one asked for", || {
            let status = String::from_utf8(self.wpctl(&["status"]).stdout).unwrap();
            let asked = status.split_once("Default Configured Devices:").unwrap().1.lines().find_map(|line| line.split_once("Audio/Source").map(|(_, name)| name.trim().to_owned()));
            asked.is_some() && asked == self.default_source()
        });
    }

    fn volume(&self, node: &str) -> Option<f32> {
        let out = self.wpctl(&["get-volume", node]);
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).split_whitespace().nth(1)?.parse().ok()
    }

    fn muted(&self, node: &str) -> Option<bool> {
        let out = self.wpctl(&["get-volume", node]);
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).contains("MUTED"))
    }

    fn state_revision(&self) -> u64 {
        fs::metadata(self.path().join("olo-voice.json")).unwrap().ino()
    }
}

thread_local! {
    /// The loop of the test's own PipeWire connection ([`Graph`]), turned in
    /// every wait of the test. PipeWire asks a stream's client for what it
    /// needs of the stream: while a reader of the test's that is not yet
    /// streaming goes unanswered, the links of the group it records from
    /// stay unfinished, and the engine opens its captures again after a
    /// second and after two more.
    static OWN_LOOP: RefCell<Option<pw::main_loop::MainLoopRc>> = const { RefCell::new(None) };
}

/// A pause in a wait, the test's PipeWire connection answered meanwhile.
fn turn(pause: Duration) {
    match OWN_LOOP.with(|own| own.borrow().clone()) {
        Some(own) => {
            own.loop_().iterate(pw::loop_::Timeout::Finite(pause));
        }
        None => std::thread::sleep(pause),
    }
}

/// A command run to its end, the test's PipeWire connection answered
/// meanwhile. What it prints is read as it comes, so a pipe that fills
/// stops nothing. One that has not ended by the hang guard (a sound server
/// stopped under it) is ended, and the test with it, which lets go of
/// whatever it holds stopped.
fn run(command: &mut Command) -> Output {
    fn read(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = pipe.read_to_end(&mut all);
            all
        })
    }
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run a command on the private graph");
    let (stdout, stderr) = (read(child.stdout.take().unwrap()), read(child.stderr.take().unwrap()));
    let deadline = Instant::now() + HANG_GUARD;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        turn(Duration::from_millis(5));
    };
    let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
    let Some(status) = status else {
        panic!("{command:?} had not ended after {HANG_GUARD:?}. It printed: {} {}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
    };
    Output { status, stdout, stderr }
}

/// See [`Sandbox::pulse_calls`]. The server's socket is aside meanwhile,
/// and back in its place when this goes.
struct Calls {
    gate: UnixListener,
    socket: PathBuf,
    aside: PathBuf,
}

impl Calls {
    /// The service's next call, which waits for its answer (five seconds,
    /// then it has failed). Dropped, it fails at once.
    fn next(&self, what: &str) -> UnixStream {
        self.next_by(Instant::now() + HANG_GUARD, what)
    }

    fn next_by(&self, deadline: Instant, what: &str) -> UnixStream {
        self.next_unless(deadline, what, || false).unwrap()
    }

    /// None once `over`, with no call left.
    fn next_unless(&self, deadline: Instant, what: &str, mut over: impl FnMut() -> bool) -> Option<UnixStream> {
        let mut call = None;
        wait_until(deadline, what, || {
            let ended = over();
            call = self.gate.accept().ok().map(|(stream, _)| stream);
            call.is_some() || ended
        });
        call.inspect(|call| call.set_nonblocking(false).unwrap())
    }

    /// The service's next call that mutes or unmutes a source, held at
    /// that request, the service waiting for its answer. It must be the one
    /// that has `name` muted or not. The service reads the devices before
    /// it writes a mute: the calls that come first are passed on to the
    /// server, and so is what this one asks before the mute (who it is, and
    /// its name). One hang guard is for all of them.
    fn next_mute(&self, what: &str, name: &str, muted: bool) -> Held {
        let (held, asked) = self.next_muting(what);
        assert_eq!(asked, (name.to_owned(), muted), "the source the service asked to have muted or not, waiting for {what}");
        held
    }

    /// The same whichever source it is, and muted or not: which, it says.
    fn next_muting(&self, what: &str) -> (Held, (String, bool)) {
        self.next_asking(what, source_mute)
    }

    /// The same for the request that `asks` knows, with what it says of it.
    fn next_asking<T: Send + 'static>(&self, what: &str, asks: fn(&[u8]) -> Option<T>) -> (Held, T) {
        self.next_asking_by(Instant::now() + HANG_GUARD, what, asks, || false).unwrap()
    }

    /// None when it is `over` before the service asked for that.
    fn next_asking_by<T: Send + 'static>(&self, deadline: Instant, what: &str, asks: fn(&[u8]) -> Option<T>, mut over: impl FnMut() -> bool) -> Option<(Held, T)> {
        loop {
            // (A wait looks at the clock only when it has to wait. A
            // service that calls without end is always ready.)
            assert!(Instant::now() < deadline, "timed out waiting for {what}: the service made only other calls");
            let call = self.next_unless(deadline, what, &mut over)?;
            let server = UnixStream::connect(&self.aside).unwrap();
            let answered = relay(server.try_clone().unwrap(), call.try_clone().unwrap());
            let (mut from, mut to) = (call.try_clone().unwrap(), server.try_clone().unwrap());
            let (say, said) = mpsc::channel();
            std::thread::spawn(move || {
                let asked = loop {
                    let mut descriptor = [0u8; 20];
                    match from.read(&mut descriptor[..1]) {
                        Ok(0) => break None,
                        Ok(_) => {}
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break None,
                    }
                    let Ok(payload) = rest(&mut from, &mut descriptor) else { break None };
                    if let Some(asked) = asks(&payload) {
                        break Some(asked);
                    }
                    if to.write_all(&descriptor).and_then(|()| to.write_all(&payload)).is_err() {
                        break None;
                    }
                };
                if asked.is_none() {
                    let _ = to.shutdown(Shutdown::Write);
                }
                let _ = say.send(asked);
            });
            let mut ended = None;
            wait_until(deadline, what, || {
                ended = match said.try_recv() {
                    Err(TryRecvError::Empty) => None,
                    ended => Some(ended.unwrap_or(None)),
                };
                ended.is_some()
            });
            if let Some(asked) = ended.flatten() {
                return Some((Held { call, server, answered: Some(answered) }, asked));
            }
        }
    }

    /// `call` passed on to the server, and every later one its own again.
    fn pass(self, call: UnixStream) -> Passed {
        let server = UnixStream::connect(&self.aside).unwrap();
        drop(self);
        Passed::between(call, server)
    }

    /// `call` alone passed on: the next ones still come to the test.
    fn pass_one(&self, call: UnixStream) -> Passed {
        Passed::between(call, UnixStream::connect(&self.aside).unwrap())
    }
}

/// A call of the service's held at a request ([`Calls::next_mute`]).
/// Dropped, the call fails at once, the request never having reached the
/// server.
struct Held {
    call: UnixStream,
    server: UnixStream,
    /// How the answers end, those before the request among them.
    answered: Option<Receiver<Result<usize, String>>>,
}

impl Held {
    /// The request, by its `number`, answered as done.
    fn done(mut self, number: [u8; 5]) {
        self.call.write_all(&message(&[&[b'L', 0, 0, 0, 2], &number[..]].concat())).unwrap();
    }

    /// The `request` of a look ([`Asked::Look`]) passed on to the server
    /// after all, and the rest of it. It must be asked and answered to its
    /// end: four requests, and the two before them (who it is, its name).
    fn look(mut self, request: &[u8]) {
        self.server.write_all(&message(request)).unwrap();
        let asked = relay(self.call.try_clone().unwrap(), self.server.try_clone().unwrap());
        let ended = Passed { asked, answered: self.answered.take().unwrap() }.results();
        assert_eq!(ended, (Ok(3), Ok(6)), "what a look asked after its first request, and was answered in all");
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // (Both ends, for the relays' own handles on them.)
        let _ = self.call.shutdown(Shutdown::Both);
        let _ = self.server.shutdown(Shutdown::Both);
    }
}

/// The service's connections, passed on by the test ([`Sandbox::watcher`]).
/// Dropped, it takes no more of them, and ends once those it has are over.
struct Watcher {
    following: Arc<Mutex<Following>>,
    gate: UnixStream,
    passing: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Following {
    /// Those to cut. (Once that is done, the service's calls are short.)
    calls: Vec<UnixStream>,
    cut: bool,
    /// The device watcher asked again to be told of changes, in vain.
    refused: bool,
    /// What a connection asks waits while this is locked. Each has the one
    /// that was here when it was made ([`Watcher::holding`]).
    passing: Arc<Mutex<()>>,
    /// How often the devices were asked for (command 20 comes first).
    asked: usize,
}

impl Watcher {
    /// The service is told of no change any more, however often it asks to
    /// be, and so has no device list. (Its two connections for that are cut,
    /// with any other: news it has not read yet would still have it ask for
    /// the devices on the second.) Its later calls are passed on as before.
    fn cut(&self) {
        let mut following = self.following.lock().unwrap();
        following.cut = true;
        for call in following.calls.drain(..) {
            let _ = call.shutdown(Shutdown::Both);
        }
    }

    /// While `meanwhile` runs, what the service asks on the connections it
    /// has waits, the device watcher's: it learns of no change until then.
    /// Its later calls are passed on as before.
    fn holding(&self, meanwhile: impl FnOnce()) {
        let passing = std::mem::take(&mut self.following.lock().unwrap().passing);
        let _held = passing.lock().unwrap();
        meanwhile();
    }

    /// Waits until the service was given a new list, made after this began.
    /// Each `change` to a device has the device watcher ask for one. It gives
    /// that before it asks again, unless the service has the same already:
    /// what it asks first can be for news from before. So it has to ask
    /// three times.
    fn told(&self, change: impl Fn()) {
        let asked = || self.following.lock().unwrap().asked;
        let before = asked();
        wait_for("the device watcher to ask three times", || {
            change();
            asked() >= before + 3
        });
    }

    /// Waits until the service knows that it has no list: the device watcher
    /// says so before it asks again, and the boost comes after that.
    fn missed(&self, sandbox: &Sandbox) {
        wait_for("the device watcher to ask again", || self.following.lock().unwrap().refused);
        sandbox.boost("mic", 3.0);
        wait_for("the service to say the boost", || sandbox.status().boost_db == 3.0);
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.cut();
        let _ = self.gate.shutdown(Shutdown::Both);
        let _ = self.passing.take().unwrap().join();
    }
}

/// What the service asks on `call`, passed on to the server until it asks
/// to be told of changes (command 35) while that is cut, and the answers.
fn follow(mut call: UnixStream, mut server: UnixStream, following: &Mutex<Following>) {
    let answers = relay(server.try_clone().unwrap(), call.try_clone().unwrap());
    let passing = {
        let mut following = following.lock().unwrap();
        if !following.cut {
            following.calls.push(call.try_clone().unwrap());
        }
        following.passing.clone()
    };
    let mut descriptor = [0u8; 20];
    while call.read_exact(&mut descriptor[..1]).is_ok() {
        let Ok(payload) = rest(&mut call, &mut descriptor) else { break };
        if payload.starts_with(&[b'L', 0, 0, 0, 35]) {
            let mut following = following.lock().unwrap();
            following.refused |= following.cut;
            if following.cut {
                break;
            }
        }
        if payload.starts_with(&[b'L', 0, 0, 0, 20]) {
            following.lock().unwrap().asked += 1;
        }
        drop(passing.lock());
        if server.write_all(&descriptor).and_then(|()| server.write_all(&payload)).is_err() {
            break;
        }
    }
    let _ = server.shutdown(Shutdown::Both);
    let _ = call.shutdown(Shutdown::Both);
    let _ = answers.recv();
}

/// A pipe with a name.
fn pipe(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the name is a string that ends in a zero.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
}

/// A log that is not read: once it is full, a program that writes to it
/// waits.
struct Unread {
    path: PathBuf,
    reader: fs::File,
}

impl Unread {
    fn new(sandbox: &Sandbox) -> Self {
        let path = sandbox.path().join("log");
        pipe(&path);
        let reader = fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path).unwrap();
        Self { path, reader }
    }

    /// The end a program writes to, and waits at.
    fn writer(&self) -> fs::File {
        fs::OpenOptions::new().write(true).open(&self.path).unwrap()
    }

    fn fill(&self) {
        let mut log = fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&self.path).unwrap();
        let mut bytes = 4096;
        loop {
            match log.write(&[b'.'; 4096][..bytes]) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock && bytes > 1 => bytes = 1,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) => panic!("filling the log: {e}"),
            }
        }
    }
}

/// What became of a call passed on to the server ([`Calls::pass`]), each
/// way ([`relay`]): what the service asked, and what it was answered. Every
/// call asks two things to reach the server (who it is, and its name) and
/// then what it is for. One that gave up while held has closed its end.
struct Passed {
    asked: Receiver<Result<usize, String>>,
    answered: Receiver<Result<usize, String>>,
}

impl Passed {
    fn between(call: UnixStream, server: UnixStream) -> Self {
        Self { asked: relay(call.try_clone().unwrap(), server.try_clone().unwrap()), answered: relay(server, call) }
    }

    /// How each way ended, once both have.
    fn results(self) -> (Result<usize, String>, Result<usize, String>) {
        let (mut asked, mut answered) = (None, None);
        wait_for("the call passed on to end", || {
            for (ended, way) in [(&mut asked, &self.asked), (&mut answered, &self.answered)] {
                if ended.is_none() {
                    *ended = match way.try_recv() {
                        Ok(ended) => Some(ended),
                        Err(TryRecvError::Empty) => None,
                        Err(TryRecvError::Disconnected) => Some(Err("its relay went without saying how it ended".to_string())),
                    };
                }
            }
            asked.is_some() && answered.is_some()
        });
        (asked.unwrap(), answered.unwrap())
    }
}

/// The source a Pulse request mutes or unmutes, by name, and which of the
/// two, when the request does that (command 40). Each value has a letter
/// before it that says what it is: the command, the request's number and
/// the source's index (all ones, for none) are 32-bit words, then come the
/// name, ended by a zero, and the mute, which is its letter and the last of
/// the request. One that is anything else (a source by its index, a request
/// cut short) is given as it is, which is no source's name.
fn source_mute(payload: &[u8]) -> Option<(String, bool)> {
    let request = payload.strip_prefix(&[b'L', 0, 0, 0, 40])?;
    let named = || {
        let [b'L', _, _, _, _, b'L', 0xff, 0xff, 0xff, 0xff, b't', named @ ..] = request else { return None };
        let end = named.iter().position(|byte| *byte == 0)?;
        let muted = match &named[end + 1..] {
            b"1" => true,
            b"0" => false,
            _ => return None,
        };
        Some((String::from_utf8_lossy(&named[..end]).into_owned(), muted))
    };
    Some(named().unwrap_or_else(|| (format!("not understood: {request:?}"), false)))
}

/// The source a Pulse request makes the default (command 45), and the
/// request's number as it is written there ([`Held::done`]).
fn new_default(payload: &[u8]) -> Option<(String, [u8; 5])> {
    let (number, name) = payload.strip_prefix(&[b'L', 0, 0, 0, 45])?.split_first_chunk()?;
    let name = name.strip_prefix(b"t")?.strip_suffix(&[0])?;
    Some((String::from_utf8_lossy(name).into_owned(), *number))
}

/// What the service asks of the sound server in a call ([`asks`]).
#[derive(Debug, PartialEq)]
enum Asked {
    /// The devices, by this request and three more.
    Look(Vec<u8>),
    Default(String),
    Mute(String, bool),
    /// A source's volume, whichever it is.
    Volume,
}

fn asks(payload: &[u8]) -> Option<Asked> {
    if payload.starts_with(&[b'L', 0, 0, 0, 20]) { Some(Asked::Look(payload.to_vec())) } else { writes(payload) }
}

/// The same without the looks.
fn writes(payload: &[u8]) -> Option<Asked> {
    if payload.starts_with(&[b'L', 0, 0, 0, 38]) {
        return Some(Asked::Volume);
    }
    new_default(payload).map(|(name, _)| Asked::Default(name)).or_else(|| source_mute(payload).map(|(name, muted)| Asked::Mute(name, muted)))
}

/// `payload` as a Pulse message.
fn message(payload: &[u8]) -> Vec<u8> {
    let mut message = (payload.len() as u32).to_be_bytes().to_vec();
    message.extend([0xff; 4]);
    message.extend([0; 12]);
    message.extend(payload);
    message
}

/// The rest of a Pulse message whose first byte has come: the rest of its
/// five 32-bit words, the first of them the length of what follows, and
/// that, which is given.
fn rest(from: &mut UnixStream, descriptor: &mut [u8; 20]) -> Result<Vec<u8>, String> {
    let read = |e| format!("its end came before the whole of it ({e})");
    from.read_exact(&mut descriptor[1..]).map_err(read)?;
    let mut payload = vec![0u8; u32::from_be_bytes([descriptor[0], descriptor[1], descriptor[2], descriptor[3]]) as usize];
    from.read_exact(&mut payload).map_err(read)?;
    Ok(payload)
}

/// Pulse messages from one end to the other, on a thread, which says once
/// how that ended: the whole messages passed on, when `from` ended between
/// two of them, or why it stopped otherwise. An end in the middle of a
/// message, and a message `to` no longer takes, are not that end.
fn relay(mut from: UnixStream, mut to: UnixStream) -> Receiver<Result<usize, String>> {
    fn pass(from: &mut UnixStream, to: &mut UnixStream, descriptor: &mut [u8; 20]) -> Result<(), String> {
        let payload = rest(from, descriptor)?;
        to.write_all(descriptor).and_then(|()| to.write_all(&payload)).map_err(|e| format!("the other end did not take it ({e})"))
    }

    let (say, said) = mpsc::channel();
    std::thread::spawn(move || {
        let mut passed = 0;
        let ended = loop {
            let mut descriptor = [0u8; 20];
            match from.read(&mut descriptor[..1]) {
                Ok(0) => break Ok(passed),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => break Err(format!("after {passed} messages: {e}")),
            }
            match pass(&mut from, &mut to, &mut descriptor) {
                Ok(()) => passed += 1,
                Err(why) => break Err(format!("message {}: {why}", passed + 1)),
            }
        };
        let _ = to.shutdown(Shutdown::Write);
        // (Not every test listens.)
        let _ = say.send(ended);
    });
    said
}

impl Drop for Calls {
    fn drop(&mut self) {
        let _ = fs::rename(&self.aside, &self.socket);
    }
}

fn wait_for(what: &str, ready: impl FnMut() -> bool) {
    wait_until(Instant::now() + HANG_GUARD, what, ready);
}

fn wait_until(deadline: Instant, what: &str, mut ready: impl FnMut() -> bool) {
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        turn(Duration::from_millis(20));
    }
}

#[derive(Debug, Default)]
struct Objects {
    nodes: BTreeMap<u32, String>,
    links: BTreeMap<u32, Link>,
    clients: BTreeMap<u32, pw::registry::GlobalObject<pw::properties::PropertiesBox>>,
    source_client: Option<u32>,
    microphone_streams: usize,
    processed_sources: usize,
}

#[derive(Debug)]
struct Link {
    from: u32,
    to: u32,
    serial: u64,
}

struct Graph {
    _listener: pw::registry::Listener,
    objects: Rc<RefCell<Objects>>,
    registry: pw::registry::RegistryRc,
    core: pw::core::CoreRc,
    loop_: pw::main_loop::MainLoopRc,
}

impl Drop for Graph {
    fn drop(&mut self) {
        OWN_LOOP.with(|own| own.take());
    }
}

impl Graph {
    /// The microphone `name` made the default, as Preferences does it.
    fn choose(&self, sandbox: &Sandbox, name: &str) {
        assert!(sandbox.wpctl(&["set-default", &self.node(name).unwrap().to_string()]).status.success());
        wait_for("the microphone chosen", || sandbox.default_source().as_deref() == Some(name));
    }

    /// "mic" chosen while the service runs, and the write by which it makes
    /// its source the default again, held, with the request's number. Its
    /// later calls come to the test.
    fn default_taken(&self, sandbox: &Sandbox) -> (Calls, Held, [u8; 5]) {
        self.wait("the processed source and microphone", || self.node(NODE).is_some() && self.node("mic").is_some() && sandbox.status().running);
        let source = self.node(NODE).unwrap().to_string();
        wait_for("the default processed source at full volume, not muted", || {
            sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0) && sandbox.muted(&source) == Some(false)
        });
        let calls = sandbox.pulse_calls();
        self.choose(sandbox, "mic");
        let (write, (name, number)) = calls.next_asking("the source made the default", new_default);
        assert_eq!(name, NODE);
        (calls, write, number)
    }

    /// The source muted, as an app does it.
    fn mute(&self, sandbox: &Sandbox) {
        let source = self.node(NODE).unwrap().to_string();
        assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
        wait_for("the source muted", || sandbox.muted(&source) == Some(true));
    }

    fn connect(sandbox: &Sandbox) -> Self {
        pw::init();
        let loop_ = pw::main_loop::MainLoopRc::new(None).unwrap();
        let context = pw::context::ContextRc::new(&loop_, Some(properties! { "module.rt" => "false" })).unwrap();
        let fd = UnixStream::connect(sandbox.path().join("pipewire-0")).unwrap().into();
        let core = context.connect_fd_rc(fd, None).unwrap();
        let registry = core.get_registry_rc().unwrap();
        let objects = Rc::<RefCell<Objects>>::default();
        let listener = registry
            .add_listener_local()
            .global({
                let objects = objects.clone();
                move |g| {
                    let Some(props) = g.props else { return };
                    let mut objects = objects.borrow_mut();
                    match g.type_ {
                        pw::types::ObjectType::Node => {
                            if let Some(name) = props.get("node.name") {
                                objects.nodes.insert(g.id, name.to_owned());
                                objects.microphone_streams += usize::from(name == MIC);
                                objects.processed_sources += usize::from(name == NODE);
                                if name == NODE {
                                    objects.source_client = id(props, "client.id");
                                }
                            }
                        }
                        pw::types::ObjectType::Client => {
                            objects.clients.insert(g.id, g.to_owned());
                        }
                        pw::types::ObjectType::Link => {
                            if let (Some(from), Some(to), Some(serial)) = (id(props, "link.output.node"), id(props, "link.input.node"), props.get("object.serial").and_then(|s| s.parse().ok())) {
                                objects.links.insert(g.id, Link { from, to, serial });
                            }
                        }
                        _ => {}
                    }
                }
            })
            .global_remove({
                let objects = objects.clone();
                move |id| {
                    let mut objects = objects.borrow_mut();
                    objects.nodes.remove(&id);
                    objects.links.remove(&id);
                    objects.clients.remove(&id);
                }
            })
            .register();
        OWN_LOOP.with(|own| own.replace(Some(loop_.clone())));
        Self { _listener: listener, objects, registry, core, loop_ }
    }

    fn wait(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + HANG_GUARD;
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {:?}", self.objects.borrow());
            self.loop_.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
        }
    }

    /// A request the server answers once it has read everything this
    /// connection sent before it.
    fn round_trip(&self, what: &str) {
        let pending = self.core.sync(0).unwrap();
        let replied = Rc::new(Cell::new(false));
        let _done = self
            .core
            .add_listener_local()
            .done({
                let replied = replied.clone();
                move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == pending {
                        replied.set(true);
                    }
                }
            })
            .register();
        self.wait(what, || replied.get());
    }

    fn node(&self, name: &str) -> Option<u32> {
        self.objects.borrow().nodes.iter().find_map(|(&id, n)| (n == name).then_some(id))
    }

    fn links(&self, from: &str, to: &str) -> Vec<u32> {
        let (Some(from), Some(to)) = (self.node(from), self.node(to)) else { return Vec::new() };
        self.objects.borrow().links.iter().filter_map(|(&id, link)| ((link.from, link.to) == (from, to)).then_some(id)).collect()
    }

    fn echo_links(&self) -> Vec<u64> {
        self.links("speakers", ECHO).iter().map(|id| self.objects.borrow().links[id].serial).collect()
    }

    fn stream(&self, name: &str, target: &str, direction: Direction, process: impl FnMut(&pw::stream::Stream, &mut ()) + 'static) -> (pw::stream::StreamListener<()>, pw::stream::StreamRc) {
        self.stream_with(name, properties! { "target.object" => target, "node.dont-reconnect" => "true" }, direction, process)
    }

    fn stream_with(
        &self,
        name: &str,
        mut properties: pw::properties::PropertiesBox,
        direction: Direction,
        process: impl FnMut(&pw::stream::Stream, &mut ()) + 'static,
    ) -> (pw::stream::StreamListener<()>, pw::stream::StreamRc) {
        properties.insert("node.name", name);
        properties.insert("media.type", "Audio");
        properties.insert("media.category", if direction == Direction::Input { "Capture" } else { "Playback" });
        let stream = pw::stream::StreamRc::new(self.core.clone(), name, properties).unwrap();
        let listener = stream.add_local_listener_with_user_data(()).process(process).register().unwrap();
        let mut format = spa::param::audio::AudioInfoRaw::new();
        format.set_format(spa::param::audio::AudioFormat::F32LE);
        format.set_rate(48_000);
        format.set_channels(1);
        let mut positions = [0; spa::param::audio::MAX_CHANNELS];
        positions[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
        format.set_position(positions);
        let bytes = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object { type_: spa::sys::SPA_TYPE_OBJECT_Format, id: spa::sys::SPA_PARAM_EnumFormat, properties: format.into() }),
        )
        .unwrap()
        .0
        .into_inner();
        let mut params = [spa::pod::Pod::from_bytes(&bytes).unwrap()];
        stream.connect(direction, None, pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS, &mut params).unwrap();
        (listener, stream)
    }

    /// A 1 kHz tone into the test microphone, as loud as `amplitude` says.
    fn tone(&self, amplitude: Rc<Cell<f32>>) -> (pw::stream::StreamListener<()>, pw::stream::StreamRc) {
        let mut phase = 0;
        self.stream("test-tone", "talk", Direction::Output, move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let data = &mut buffer.datas_mut()[0];
            let Some(bytes) = data.data() else { return };
            let samples = bytes.as_chunks_mut::<4>().0;
            let size = samples.len() * 4;
            for sample in samples {
                let wave = (phase as f32 * std::f32::consts::TAU / 48.0).sin();
                phase = (phase + 1) % 48;
                sample.copy_from_slice(&(wave * amplitude.get()).to_le_bytes());
            }
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = size as u32;
        })
    }

    /// A recording from the processed source, and in `peak` the loudest it
    /// has heard.
    fn listener(&self, peak: Rc<Cell<f32>>) -> (pw::stream::StreamListener<()>, pw::stream::StreamRc) {
        self.stream("test-reader", NODE, Direction::Input, move |stream, _| {
            if let Some(level) = level(stream) {
                peak.set(peak.get().max(level));
            }
        })
    }

    /// An app that records from the default microphone, whichever that is.
    fn app(&self) -> App {
        let heard = Rc::new(Heard::default());
        let stream = self.stream_with("test-app", pw::properties::PropertiesBox::new(), Direction::Input, {
            let heard = heard.clone();
            move |stream, _| {
                if let Some(level) = level(stream) {
                    heard.buffers.set(heard.buffers.get() + 1);
                    heard.last.set(level);
                    heard.loudest.set(heard.loudest.get().max(level));
                }
            }
        });
        App { heard, _stream: stream }
    }

    /// The person mutes the source (an app, the microphone key) while `app`
    /// records, and the sound server does not take the microphone's mute.
    /// It is given back with the service's later calls still held.
    fn mute_not_taken(&self, sandbox: &Sandbox, app: &App, microphone: &str) -> Calls {
        self.wait("the app to hear the person", || app.heard.last.get() > 0.1);
        let source = self.node(NODE).unwrap().to_string();
        let calls = sandbox.pulse_calls();
        assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
        drop(calls.next_mute("the microphone's mute", microphone, true));
        self.wait("the app to hear nothing", || app.heard.last.get() < QUIET);
        app.heard.loudest.set(0.0);
        calls
    }

    /// Waits until `app` has recorded from `from` for a while, and checks
    /// that it heard nothing since the source was muted.
    fn hears_nothing(&self, app: &App, from: &str) {
        self.wait("the app to record from the microphone that is left", || !self.links(from, "test-app").is_empty());
        let recorded = app.heard.buffers.get();
        self.wait("the app to record", || app.heard.buffers.get() >= recorded + 20);
        assert!(app.heard.loudest.get() < QUIET, "the app heard the person, who had muted: {}", app.heard.loudest.get());
    }
}

/// What counts for silence, of full scale.
const QUIET: f32 = 0.001;

struct App {
    heard: Rc<Heard>,
    _stream: (pw::stream::StreamListener<()>, pw::stream::StreamRc),
}

#[derive(Default)]
struct Heard {
    buffers: Cell<usize>,
    last: Cell<f32>,
    loudest: Cell<f32>,
}

/// How loud the next buffer of a recording is, if there is one.
fn level(stream: &pw::stream::Stream) -> Option<f32> {
    let mut buffer = stream.dequeue_buffer()?;
    let data = &mut buffer.datas_mut()[0];
    let offset = data.chunk().offset() as usize;
    let size = data.chunk().size() as usize;
    let bytes = data.data()?.get(offset..offset + size)?;
    Some(bytes.as_chunks::<4>().0.iter().map(|s| f32::from_le_bytes(*s).abs()).fold(0.0f32, f32::max))
}

fn id(dict: &spa::utils::dict::DictRef, key: &str) -> Option<u32> {
    dict.get(key)?.parse().ok()
}

#[test]
#[ignore = "live: starts private PipeWire and WirePlumber servers"]
fn restores_the_default_source_after_pipewire_restarts() {
    let sandbox = Sandbox::new("recording");
    let server = sandbox.server();
    let voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the initial processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    wait_for("the initial default source", || sandbox.default_source().as_deref() == Some(NODE));
    let pid = voice.0.id();
    let reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the active recording and its latency", || {
        let status = sandbox.status();
        status.active && status.latency_ms > 0
    });

    drop(server);
    wait_for("stopped status after PipeWire dies", || {
        let status = sandbox.status();
        status.pid == pid && !status.running
    });
    let stopped = sandbox.status();
    drop(reader);
    drop(graph);
    let _server = sandbox.server();
    let graph = Graph::connect(&sandbox);
    graph.wait("a new processed source after PipeWire restarts", || graph.node(NODE).is_some() && sandbox.status().running);
    wait_for("the restored default source", || sandbox.default_source().as_deref() == Some(NODE));
    assert_eq!(sandbox.status().pid, pid);
    assert!(!stopped.active && !stopped.echo_cancelling);
    assert_eq!((stopped.latency_ms, stopped.frame_us, stopped.dropouts), (0, 0, 0));
}

#[test]
#[ignore = "live: delivers a core error while a private PipeWire server cannot reply"]
fn retires_an_idle_engine_when_the_core_stops_answering() {
    let sandbox = Sandbox::new("calls");
    let (_pulse, _wireplumber, pipewire) = sandbox.server();
    let voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the idle processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let client: pw::client::Client = {
        let objects = graph.objects.borrow();
        graph.registry.bind(&objects.clients[&objects.source_client.unwrap()]).unwrap()
    };

    // Queue the error for the voice connection before freezing the server.
    // The server answers a round trip in the turn of its loop that read it,
    // and writes the error to the voice connection in the turn after the
    // one that took it. So the first answer comes a turn before the error
    // is written, and the second can come in that very turn, ahead of the
    // write: the server was frozen between the two 1 run in 10 with one
    // round trip, and with two. The third is read only in a later turn.
    let voice_held = voice.paused();
    client.error(pw::core::PW_ID_CORE, -libc::EPROTO, "test core error");
    graph.round_trip("the core to take the error");
    graph.round_trip("the core's next turn");
    graph.round_trip("the core to have written the error to the voice connection");
    let pipewire_held = pipewire.paused();
    drop(voice_held);
    wait_for("stopped status after the core stops answering", || !sandbox.status().running);
    drop(pipewire_held);

    graph.wait("a new processed source on the recovered core", || graph.objects.borrow().processed_sources == 2 && sandbox.status().running);
    assert_eq!(sandbox.status().pid, voice.0.id());
}

#[test]
#[ignore = "live: reconnects a private Pulse server during native recording"]
fn preserves_a_new_readers_gain_when_the_device_list_returns() {
    let sandbox = Sandbox::new("calls");
    let (pulse, _wireplumber, _pipewire) = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some());
    wait_for("the initial default source", || sandbox.default_source().as_deref() == Some(NODE));
    let reader = graph.stream("first-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the first reader's recording status", || sandbox.status().active);

    // Holding the watcher's connection open keeps the replacement device
    // list pending.
    let (gate, reconnect) = sandbox.lose_pulse(pulse);
    drop(reader);
    graph.wait("the first reader to stop", || !sandbox.status().active);
    let reader = graph.stream("second-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the second reader's recording status", || sandbox.status().active);
    let source = graph.node(NODE).unwrap().to_string();
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    let mic = graph.node("mic").unwrap().to_string();
    assert!(sandbox.wpctl(&["set-default", &mic]).status.success());
    wait_for("the temporary native default", || sandbox.default_source().as_deref() == Some("mic"));

    drop(reconnect);
    drop(gate);
    fs::remove_file(sandbox.pulse_socket()).unwrap();
    let _pulse = sandbox.pulse();
    wait_for("the voice service to reclaim the default after Pulse returns", || sandbox.default_source().as_deref() == Some(NODE));
    let revision = sandbox.state_revision();
    wait_for("the state save after processing the new device list", || sandbox.state_revision() != revision);
    assert!(sandbox.status().active, "the second reader is still recording from the processed source");
    assert_eq!(sandbox.volume(&source), Some(0.40), "the new reader keeps its gain");
    drop(reader);
    graph.wait("the second reader to stop", || !sandbox.status().active);
    wait_for("the source volume to reset after the second reader stops", || sandbox.volume(&source) == Some(1.0));
}

/// A change of settings waited for the device list. With the Pulse server
/// away and PipeWire and the engine well, echo cancellation turned off in
/// Preferences stayed on, and a boost was not applied.
#[test]
#[ignore = "live: changes settings while a private Pulse server is away"]
fn applies_changed_settings_while_the_device_list_is_away() {
    let sandbox = Sandbox::new("calls");
    let (pulse, _wireplumber, _pipewire) = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    // (The service has made the source the default and put it at 100% by
    // now. Asked of the Pulse server as it goes, each waits out the
    // connection's five seconds before the service reads its settings.)
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the recording running with both its captures", || {
        matches!(reader.1.state(), pw::stream::StreamState::Streaming) && sandbox.status().active && !graph.links("mic", MIC).is_empty() && !graph.echo_links().is_empty()
    });
    // (The capture's node and how many there have been: a capture opened
    // again is another node, which PipeWire may give the same id, and it is
    // listed a moment after the old one goes.)
    let capture = (graph.node(MIC), graph.objects.borrow().microphone_streams);
    assert!(capture.0.is_some());

    let _away = sandbox.lose_pulse(pulse);
    sandbox.set("echo=off");
    sandbox.boost("mic", 9.0);
    graph.wait("the echo reference to go and the boost to be said", || {
        let status = sandbox.status();
        graph.node(ECHO).is_none() && !status.echo_cancelling && status.boost_db == 9.0
    });
    // The microphone's route did not change: its capture was not opened
    // again, which would be a gap in the recording.
    assert_eq!((graph.node(MIC), graph.objects.borrow().microphone_streams), capture);
    assert!(sandbox.status().active);
}

/// The status said echo was cancelled whenever the setting and the output
/// called for it, with the speakers' monitor unlinked too.
#[test]
#[ignore = "live: unlinks the echo reference during a recording on a private PipeWire graph"]
fn says_echo_is_not_cancelled_while_the_speakers_monitor_is_unlinked() {
    let sandbox = Sandbox::new("calls");
    let (_pulse, wireplumber, _pipewire) = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    // (The service has made the source the default by now. With WirePlumber
    // stopped that request is not answered, and each of the service's
    // passes would wait out the Pulse connection's five seconds.)
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let _reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the recording with its echo reference", || {
        let status = sandbox.status();
        status.active && status.echo_cancelling && !graph.echo_links().is_empty()
    });

    // Nothing links the monitor again while WirePlumber is stopped.
    let held = wireplumber.paused();
    for link in graph.links("speakers", ECHO) {
        graph.registry.destroy_global(link).into_result().unwrap();
    }
    graph.wait("the status to say echo is not cancelled", || !sandbox.status().echo_cancelling);
    assert!(sandbox.status().active);
    drop(held);
    graph.wait("the echo reference linked and said again", || !graph.echo_links().is_empty() && sandbox.status().echo_cancelling);
}

/// A source's volume is set to 100% when the service first lists it. An
/// app already recording from it by then had its gain taken away.
#[test]
#[ignore = "live: holds a private Pulse server while a recording starts"]
fn keeps_the_gain_of_an_app_recording_before_the_source_is_first_listed() {
    let sandbox = Sandbox::with(serde_json::json!({"enabled": false, "mode": "calls", "echo_cancellation": true, "noise": "off", "normalize": false}));
    let (pulse, _wireplumber, _pipewire) = sandbox.server();
    let _voice = sandbox.voice();
    wait_for("the service's first device list", || sandbox.status().microphone.as_deref() == Some("mic"));

    // The service's device list stays as it is, without the source.
    let held = pulse.paused();
    sandbox.set("enabled=on");
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let _reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the recording", || sandbox.status().active);
    let source = graph.node(NODE).unwrap().to_string();
    let mic = graph.node("mic").unwrap().to_string();
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    assert!(sandbox.wpctl(&["set-mute", &mic, "1"]).status.success());
    drop(held);

    // The source takes its microphone's mute when the service first lists it.
    wait_for("the source muted as its microphone is", || sandbox.muted(&source) == Some(true));
    assert_eq!(sandbox.volume(&source), Some(0.40), "the recording app keeps its gain");
    assert!(sandbox.status().active);
}

/// The reset at a recording's end compared the level in the list in hand.
/// An app's last change was not in it yet, so nothing was written and the
/// next recording began at that app's gain.
#[test]
#[ignore = "live: holds a private Pulse server while a recording ends"]
fn resets_a_gain_set_just_before_the_recording_ended() {
    let sandbox = Sandbox::new("calls");
    let (pulse, _wireplumber, _pipewire) = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the recording", || sandbox.status().active);

    // The service's device list stays as it is: the source at 100%.
    let held = pulse.paused();
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    drop(reader);
    graph.wait("the recording's end", || !sandbox.status().active);
    drop(held);
    wait_for("the source back at full volume", || sandbox.volume(&source) == Some(1.0));
}

/// The first reset asked whether anything recorded at the start of the
/// service's pass, before it made the source the default: a call the sound
/// server can take a moment over. An app that began to record meanwhile and
/// set its gain had it put to 100%.
#[test]
#[ignore = "live: holds a call to a private Pulse server while a recording starts"]
fn keeps_the_gain_of_an_app_that_began_recording_while_the_default_was_set() {
    let sandbox = Sandbox::with(serde_json::json!({"enabled": false, "mode": "calls", "echo_cancellation": true, "noise": "off", "normalize": false}));
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    wait_for("the service's first device list", || sandbox.status().microphone.as_deref() == Some("mic"));
    let graph = Graph::connect(&sandbox);
    let _player = graph.tone(Rc::new(Cell::new(0.12)));

    // The service's first call once the list has its source makes it the
    // default. It is held here, the service waiting in it.
    let calls = sandbox.pulse_calls();
    sandbox.set("enabled=on");
    let held = calls.next("the service to make its source the default");
    let peak = Rc::new(Cell::new(0.0f32));
    let _reader = graph.listener(peak.clone());
    // (The tone heard: the engine has counted the recording, which is what
    // turns its captures on.)
    graph.wait("the recording to hear the tone", || peak.get() > 0.05);
    let source = graph.node(NODE).unwrap().to_string();
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    calls.pass(held);

    // (Said at the service's next pass: the first reset is behind it.)
    graph.wait("the service to say it records", || sandbox.status().active);
    assert_eq!(sandbox.volume(&source), Some(0.40), "the recording app keeps its gain");
}

/// A native reader can come and go while the service waits for Pulse
/// to make the processed microphone the default.
#[test]
#[ignore = "live: holds a default change on a private Pulse server through a whole recording"]
fn resets_the_gain_of_a_recording_that_ended_while_the_default_was_set() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let _player = graph.tone(Rc::new(Cell::new(0.12)));
    let (calls, write, number) = graph.default_taken(&sandbox);
    let peak = Rc::new(Cell::new(0.0f32));
    let reader = graph.listener(peak.clone());
    graph.wait("the recording to hear the tone", || peak.get() > 0.05);
    let source = graph.node(NODE).unwrap().to_string();
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    wait_for("the reader's gain", || sandbox.volume(&source) == Some(0.40));
    drop(reader);
    graph.wait("the recording's end", || graph.links(NODE, "test-reader").is_empty());
    graph.round_trip("the reader to leave the graph");
    drop(calls);
    write.done(number);

    // Wait for a later service pass, after the engine's notifications.
    wait_for("the processed microphone to become the default", || sandbox.default_source().as_deref() == Some(NODE));
    sandbox.boost("mic", 3.0);
    wait_for("the service to read the boost", || sandbox.status().boost_db == 3.0);
    assert_eq!(sandbox.volume(&source), Some(1.0), "the next reader inherited the last recording's gain");
}

/// The reset asked whether anything recorded before it reached the sound
/// server, which takes two requests and their answers. An app that began to
/// record meanwhile and set its gain had it put to 100%.
#[test]
#[ignore = "live: holds a call to a private Pulse server while a recording starts"]
fn keeps_the_gain_of_an_app_that_began_recording_while_the_reset_was_written() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let _player = graph.tone(Rc::new(Cell::new(0.12)));
    let first = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the first recording", || sandbox.status().active);

    // The reset at the first recording's end is held here, the service
    // waiting in it: it says nothing more until it is passed on.
    let calls = sandbox.pulse_calls();
    drop(first);
    let held = calls.next("the reset's write");
    let said = sandbox.state_revision();
    let peak = Rc::new(Cell::new(0.0f32));
    let _second = graph.listener(peak.clone());
    // (The tone heard: the engine has counted the recording, which is what
    // turns its captures on.)
    graph.wait("the next recording to hear the tone", || peak.get() > 0.05);
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    let (asked, answered) = calls.pass(held).results();

    wait_for("the service's pass with the reset to end", || sandbox.state_revision() != said);
    // The call reached the server, two messages asked and answered, asked
    // nothing after and ended: the reset, left unwritten. The gain is kept
    // as well by a call that gave up while it was held (one message asked),
    // by a call for something else (a third), and by one that broke.
    assert_eq!((asked, answered, sandbox.volume(&source)), (Ok(2), Ok(2), Some(0.40)), "asked, answered, and the recording app's gain");
}

/// The service, listening to "mic", with another microphone there, "usb".
/// The device watcher's connections are the test's to hold.
fn with_another_microphone(sandbox: &Sandbox, graph: &Graph) -> (Process, Watcher, impl Sized + use<>) {
    let usb = graph.stream_with("usb", properties! { "media.class" => "Audio/Source" }, Direction::Output, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the two microphones", || graph.node("mic").is_some() && graph.node("usb").is_some());
    graph.choose(sandbox, "mic");
    let watcher = sandbox.watcher();
    (sandbox.voice(), watcher, usb)
}

/// The service made its source the default once, and took that for done.
/// The microphone chosen again just then leaves the device list as the
/// service had it, so it was told nothing, and a write that failed was not
/// made again either. Apps recorded the microphone itself, not processed,
/// while the service said that it ran.
#[test]
#[ignore = "live: answers calls to a private Pulse server in its place"]
fn makes_its_source_the_default_again_after_a_write_that_did_not_hold() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (calls, failed, _) = graph.default_taken(&sandbox);
    drop(failed);
    let (lost, (name, number)) = calls.next_asking("that again, after a write that failed", new_default);
    assert_eq!(name, NODE);
    // (The server never has this one. The list stays as it was, as it does
    // when the microphone is chosen again before the service has a new one.)
    lost.done(number);
    drop(calls);
    wait_for("the source the default, after a write that was undone", || sandbox.default_source().as_deref() == Some(NODE));
}

/// A microphone chosen just before the service wrote the default again was
/// lost: it wrote its source over it by the list it had, the next list
/// named the source, and the service went on with the microphone before.
#[test]
#[ignore = "live: holds the device watcher of a service on a private graph"]
fn a_microphone_chosen_before_a_timed_write_is_followed() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let graph = Graph::connect(&sandbox);
    let (_voice, watcher, _usb) = with_another_microphone(&sandbox, &graph);
    let (calls, failed, _) = graph.default_taken(&sandbox);
    drop(failed);
    watcher.holding(|| {
        graph.choose(&sandbox, "usb");
        // (Whether it writes or looks first, all of it, on the devices as
        // they are now.)
        let call = calls.next("the service's next call, the pause over");
        let _ = calls.pass(call).results();
        sandbox.default_settled();
    });
    wait_for("the service to follow the microphone chosen", || sandbox.status().microphone.as_deref() == Some("usb") && sandbox.default_source().as_deref() == Some(NODE));
}

/// Turned off just after another microphone was chosen, the service made
/// the one before it the default, by the list it had. The choice was lost
/// with nothing left that could take it up.
#[test]
#[ignore = "live: holds the device watcher of a service on a private graph"]
fn turned_off_before_its_list_came_leaves_the_microphone_chosen_since() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let graph = Graph::connect(&sandbox);
    let (_voice, watcher, _usb) = with_another_microphone(&sandbox, &graph);
    let (calls, failed, _) = graph.default_taken(&sandbox);
    drop(failed);
    watcher.holding(|| {
        graph.choose(&sandbox, "usb");
        drop(calls);
        sandbox.set("enabled=off");
        graph.wait("the source gone", || graph.node(NODE).is_none());
        sandbox.default_settled();
    });
    assert_eq!(sandbox.default_source().as_deref(), Some("usb"));
}

/// The other way round: the write was taken a moment ago, and neither the
/// list nor the sound server says so yet (WirePlumber has to act on it). A
/// service that went by either would leave the default with a source that
/// is gone.
#[test]
#[ignore = "live: answers a service on a private graph in the server's place"]
fn turned_off_just_after_its_write_gives_the_microphone_back() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (calls, write, number) = graph.default_taken(&sandbox);
    write.done(number);
    sandbox.set("enabled=off");
    // (Until it reads that it is turned off, a new list or the end of a
    // pause has it make its source the default again: taken too.)
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let (write, (name, number)) = calls.next_asking_by(deadline, "the microphone given back", new_default, || false).unwrap();
        if name == "mic" {
            break;
        }
        assert_eq!(name, NODE);
        write.done(number);
    }
}

/// The `voice` service, asked to quit in the middle of a pass, looks at the
/// devices once and writes the microphone's mute, both in that pass and
/// before anything else. It writes that again when it fails. `goes_on` lets
/// go of what the service waits in.
fn quits_muting_first(sandbox: &Sandbox, voice: &mut Process, calls: &Calls, goes_on: impl FnOnce()) {
    let (pass, asked_to) = (sandbox.state_revision(), Instant::now());
    voice.signal(libc::SIGTERM);
    voice.taken(libc::SIGTERM);
    goes_on();
    let mut ended = || voice.0.try_wait().unwrap().is_some();
    for (step, asks) in [("look", asks as fn(&[u8]) -> Option<Asked>), ("mute", asks), ("second mute", writes)] {
        let Some((call, asked)) = calls.next_asking_by(Instant::now() + HANG_GUARD, "what the service asks next, to quit", asks, &mut ended) else {
            // (The disk these tests use can hold up a file the service saves
            // until its timer ends it. A person's is in memory. A service
            // that failed says so by its status, and one that left by itself
            // has removed its state.)
            let status = voice.0.wait().unwrap();
            assert_eq!(status.code(), Some(0), "the service failed: {status}");
            assert!(sandbox.path().join("olo-voice.json").exists(), "the service left without the mute");
            eprintln!("held up by the disk: no {step}, and this run shows nothing of it");
            return;
        };
        if step == "look" {
            let Asked::Look(request) = &asked else { panic!("asked before the look: {asked:?}") };
            call.look(request);
            continue;
        }
        // (Held up until its own time to quit is over, it gives the default
        // back, and leaves the mute to the next service by that name.)
        let late = step == "second mute" && asked == Asked::Default("mic".into()) && asked_to.elapsed() >= QUIT_WITHIN;
        if !late {
            assert_eq!(asked, Asked::Mute("mic".into(), true), "the {step}");
        }
        assert_eq!(sandbox.names(), Some(vec!["mic".into()]));
        if step == "mute" {
            // (Said at a pass's end.)
            assert_eq!(sandbox.state_revision(), pass, "the mute came a pass late");
        }
        if late {
            eprintln!("held up by the disk: no time left for a second mute, and this run shows nothing of it");
            return;
        }
    }
}

/// Asked to quit, the service first made its source the default, when its
/// list named the microphone. A sound server slow to answer that took all
/// the time the service has. It ended without the read that shows a mute
/// made just before, which was lost: no name was kept for the next one.
#[test]
#[ignore = "live: holds a call to a private Pulse server while the service quits"]
fn a_mute_is_read_before_a_service_quits() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let watcher = sandbox.watcher();
    let mut voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (calls, write, _) = graph.default_taken(&sandbox);
    let mic = graph.node("mic").unwrap().to_string();
    // (A new list, which is answered at once: it names the microphone.)
    watcher.told(|| assert!(sandbox.wpctl(&["set-volume", &mic, "1%-"]).status.success()));
    watcher.holding(|| {
        graph.mute(&sandbox);
        quits_muting_first(&sandbox, &mut voice, &calls, || drop(write));
    });
}

/// The same mute was lost to a write that a look led to: asked to quit while
/// it looked, the service went on and made its source the default.
#[test]
#[ignore = "live: holds a call to a private Pulse server while the service quits"]
fn a_service_asked_to_quit_while_it_looks_writes_no_default() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let mut voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (calls, write, _) = graph.default_taken(&sandbox);
    drop(write);
    // (A new list has it write without a look. That fails too, and the pause
    // begins again.)
    let deadline = Instant::now() + HANG_GUARD;
    let (look, request) = loop {
        if let (look, Asked::Look(request)) = calls.next_asking_by(deadline, "the service's look, the pause over", asks, || false).unwrap() {
            break (look, request);
        }
    };
    graph.mute(&sandbox);
    quits_muting_first(&sandbox, &mut voice, &calls, || look.look(&request));
}

/// Asked to quit earlier in such a pass, the service began to look all the
/// same. It then read the devices twice before the mute, and a sound server
/// can take seconds for each.
#[test]
#[ignore = "live: holds the service's log while it quits"]
fn a_service_asked_to_quit_before_it_looks_does_not_look() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    sandbox.keep_unreadable();
    let mut log = Unread::new(&sandbox);
    let mut voice = Process(sandbox.command(VOICE).arg("--service").stderr(log.writer()).spawn().expect("start the voice service"));
    let graph = Graph::connect(&sandbox);
    let (calls, write, _) = graph.default_taken(&sandbox);
    // (Once it says the boost, it has done with whatever came before: the
    // next pass is for the end of its pause, to look. The names could not be
    // read so far, so each pass tries again, and before that.)
    drop(write);
    sandbox.boost("mic", 3.0);
    let deadline = Instant::now() + HANG_GUARD;
    while calls.next_asking_by(deadline, "the service to say the boost", writes, || sandbox.status().boost_db == 3.0).is_some() {}
    // Hold the service in the same pass, after its first signal check
    // but before the device lookup. It can no longer wait on a pipe in
    // place of the names, so hold the warning about a damaged list.
    let new = sandbox.path().join("names.new");
    fs::write(&new, b"[").unwrap();
    log.fill();
    fs::rename(new, sandbox.kept_names()).unwrap();
    let call = format!("/proc/{}/syscall", voice.0.id());
    wait_for("the service writing the warning", || {
        let call = fs::read_to_string(&call).unwrap();
        let mut fields = call.split_whitespace();
        fields.next().and_then(|n| n.parse().ok()) == Some(libc::SYS_write) && fields.next() == Some("0x2")
    });
    graph.mute(&sandbox);
    quits_muting_first(&sandbox, &mut voice, &calls, || {
        log.reader.read_exact(&mut [0; 4096]).unwrap();
    });
}

/// Asked to quit during a write of the default, the service went on to put
/// back the volume of a source nothing recorded from any more. That could
/// take the time to read the same mute.
#[test]
#[ignore = "live: holds a call to a private Pulse server while the service quits"]
fn a_mute_is_read_before_a_service_that_quits_resets_the_volume() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let watcher = sandbox.watcher();
    let mut voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the recording", || sandbox.status().active);
    let (calls, write, _) = graph.default_taken(&sandbox);
    let mic = graph.node("mic").unwrap().to_string();
    // The service is in that write until it fails. Its next pass is for the
    // new list that comes meanwhile, and writes the default at once. The
    // recording has ended by then, so the volume is to be put back too. The
    // mute is not in that list.
    watcher.told(|| assert!(sandbox.wpctl(&["set-volume", &mic, "1%-"]).status.success()));
    drop(reader);
    graph.wait("the recording's end", || graph.links(NODE, "test-reader").is_empty());
    graph.mute(&sandbox);
    drop(write);
    let (write, (name, _)) = calls.next_asking("the source made the default for the new list", new_default);
    assert_eq!(name, NODE);
    quits_muting_first(&sandbox, &mut voice, &calls, || drop(write));
}

/// A test above counts on [`relay`] to say that a call asked two things
/// and ended. A relay that took a call cut short for one that ended would
/// let that test pass with the reset written.
#[test]
fn a_relay_tells_a_call_cut_short_from_one_that_ended() {
    // The asking end, the server's end, and how the relay between them ended.
    fn ends() -> (UnixStream, UnixStream, Receiver<Result<usize, String>>) {
        let ((asking, from), (to, server)) = (UnixStream::pair().unwrap(), UnixStream::pair().unwrap());
        server.set_read_timeout(Some(HANG_GUARD)).unwrap();
        (asking, server, relay(from, to))
    }
    let ended = |relay: Receiver<Result<usize, String>>| relay.recv_timeout(HANG_GUARD).expect("the relay to end");
    let two = [message(b"who"), message(b"")].concat();
    let third = message(b"a volume");

    // Two whole messages, then the call's end.
    let (mut asking, mut server, relay) = ends();
    asking.write_all(&two).unwrap();
    asking.shutdown(Shutdown::Write).unwrap();
    let mut got = Vec::new();
    server.read_to_end(&mut got).unwrap();
    assert_eq!((ended(relay), got), (Ok(2), two.clone()));

    // The call's end in the middle of a third.
    let (mut asking, mut server, relay) = ends();
    asking.write_all(&two).unwrap();
    asking.write_all(&third[..third.len() - 3]).unwrap();
    asking.shutdown(Shutdown::Write).unwrap();
    let mut got = Vec::new();
    server.read_to_end(&mut got).unwrap();
    let ended_as = ended(relay);
    assert!(ended_as.is_err() && got == two, "a call cut short in its third message ended as {ended_as:?}, {} bytes passed on", got.len());

    // Stop reading after the second message. A concurrent test can fork
    // with a copy of the socket. Closing our descriptor alone can let
    // the third write succeed before that child reaches exec.
    let (mut asking, mut server, relay) = ends();
    asking.write_all(&two).unwrap();
    let mut got = vec![0; two.len()];
    server.read_exact(&mut got).unwrap();
    assert_eq!(got, two);
    server.shutdown(Shutdown::Read).unwrap();
    asking.write_all(&third).unwrap();
    asking.shutdown(Shutdown::Write).unwrap();
    let ended_as = ended(relay);
    assert!(ended_as.is_err(), "a third message the server did not take ended as {ended_as:?}");
}

/// A reset whose write failed stayed for the service's next pass, and
/// nothing brings one: no device list comes for a source nothing changes.
/// The next recording began at the last app's gain.
#[test]
#[ignore = "live: fails a call to a private Pulse server after a recording"]
fn tries_the_reset_again_after_a_write_that_failed() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0));
    let reader = graph.stream("test-reader", NODE, Direction::Input, |stream, _| drop(stream.dequeue_buffer()));
    graph.wait("the recording with its echo reference", || sandbox.status().active && !graph.echo_links().is_empty());
    assert!(sandbox.wpctl(&["set-volume", &source, "0.40"]).status.success());
    // The service has the list with that level once it acts on a later
    // one: another default output, whose monitor its engine then listens
    // to. No list after that one differs, so none is given to the service,
    // and nothing but the service's own retry makes it try the reset again.
    let _desk: pw::node::Node = graph
        .core
        .create_object(
            "adapter",
            &properties! {
                "factory.name" => "support.null-audio-sink",
                "node.name" => "desk",
                "media.class" => "Audio/Sink",
                "audio.position" => "[ MONO ]",
            },
        )
        .unwrap();
    graph.wait("the other output", || graph.node("desk").is_some());
    let desk = graph.node("desk").unwrap().to_string();
    assert!(sandbox.wpctl(&["set-default", &desk]).status.success());
    graph.wait("the echo reference from the other output", || !graph.links("desk", ECHO).is_empty());

    let calls = sandbox.pulse_calls();
    drop(reader);
    drop(calls.next("the reset's write"));
    let again = calls.next("the reset tried again");
    calls.pass(again);
    wait_for("the source back at full volume", || sandbox.volume(&source) == Some(1.0));
}

#[test]
#[ignore = "live: records through the voice service on a private PipeWire graph"]
fn heals_a_lost_capture_link_during_recording() {
    let sandbox = Sandbox::new("calls");
    let (_pulse, wireplumber, _pipewire) = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some());
    let source = graph.node(NODE);

    let amplitude = Rc::new(Cell::new(0.12f32));
    let _player = graph.tone(amplitude.clone());
    let peak = Rc::new(Cell::new(0.0f32));
    let _reader = graph.listener(peak.clone());

    graph.wait("the original signal through the processed source", || peak.get() > 0.08 && !graph.links("mic", MIC).is_empty());
    graph.wait("the echo reference from the speakers", || !graph.echo_links().is_empty());
    let echo_links = graph.echo_links();
    for (level, threshold, hold_linking) in [(0.28, 0.20, false), (0.58, 0.40, true)] {
        let links = graph.links("mic", MIC);
        assert!(!links.is_empty());
        let streams = graph.objects.borrow().microphone_streams;
        let held = hold_linking.then(|| wireplumber.paused());
        for &link in &links {
            graph.registry.destroy_global(link).into_result().unwrap();
        }
        graph.wait("removal of the old capture links", || links.iter().all(|id| !graph.objects.borrow().links.contains_key(id)));
        if hold_linking {
            // The first replacement cannot link while WirePlumber is stopped.
            // The reader and the published source are still connected.
            graph.wait("another capture after the first replacement stalls", || graph.objects.borrow().microphone_streams >= streams + 2);
        }
        drop(held);
        peak.set(0.0);
        amplitude.set(level);
        graph.wait("the new signal on the original reader after capture link loss", || peak.get() > threshold);
        assert_eq!(graph.node(NODE), source);
        assert_eq!(graph.objects.borrow().nodes.values().filter(|n| n.as_str() == MIC).count(), 1);
        assert_eq!(graph.links("mic", MIC).len(), links.len());
        assert_eq!(graph.echo_links(), echo_links);
    }

    let _fallback: pw::node::Node = graph
        .core
        .create_object(
            "adapter",
            &properties! {
                "factory.name" => "support.null-audio-sink",
                "node.name" => "fallback",
                "media.class" => "Audio/Source/Virtual",
                "audio.position" => "[ MONO ]",
            },
        )
        .unwrap();
    graph.wait("the fallback microphone", || graph.node("fallback").is_some());
    graph.registry.destroy_global(graph.node("mic").unwrap()).into_result().unwrap();
    graph.wait("capture from the fallback microphone", || !graph.links("fallback", MIC).is_empty() && sandbox.status().microphone.as_deref() == Some("fallback"));
    assert_eq!(graph.node(NODE), source);
    assert_eq!(graph.objects.borrow().processed_sources, 1);
}

/// A person muted the microphone, and the sound server did not take the
/// source's mute. At the service's next pass the device list still had the
/// source not muted, which read as someone unmuting it: the microphone was
/// unmuted for them.
#[test]
#[ignore = "live: drops a call to a private Pulse server after the microphone is muted"]
fn keeps_a_microphone_muted_when_the_sources_mute_was_not_written() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));
    // (A pass after the one that made the source the default and wrote its
    // first reset: the service's next write is the mute's.)
    sandbox.boost("mic", 3.0);
    wait_for("the service to say the first boost", || sandbox.status().boost_db == 3.0);

    let calls = sandbox.pulse_calls();
    let said = sandbox.state_revision();
    assert!(sandbox.wpctl(&["set-mute", &mic, "1"]).status.success());
    drop(calls.next_mute("the source's mute", NODE, true));
    drop(calls);
    wait_for("the service's pass with the mute to end", || sandbox.state_revision() != said);

    // Another pass, on the device list as it was.
    sandbox.boost("mic", 6.0);
    wait_for("the service to say the boost", || sandbox.status().boost_db == 6.0);
    assert_eq!(sandbox.muted(&mic), Some(true), "the microphone stays muted");

    wait_for("the source's mute written again", || sandbox.muted(&source) == Some(true));
    assert_eq!(sandbox.muted(&mic), Some(true), "the microphone stays muted");
}

/// The service writes an unmute once. One the sound server did not take
/// was written again after a pause, by a device list as old as the last
/// change: someone who had muted again meanwhile was unmuted. Not taken, an
/// unmute ends with both muted.
#[test]
#[ignore = "live: drops a call to a private Pulse server after the microphone is unmuted"]
fn mutes_both_when_an_unmute_was_not_written() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));
    assert!(sandbox.wpctl(&["set-mute", &mic, "1"]).status.success());
    wait_for("the source muted as its microphone is", || sandbox.muted(&source) == Some(true));
    // (A pass after those that wrote the first reset and the mute: the
    // service's next write is the unmute's.)
    sandbox.boost("mic", 3.0);
    wait_for("the service to say the boost", || sandbox.status().boost_db == 3.0);

    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &mic, "0"]).status.success());
    let unmute = calls.next_mute("the source's unmute", NODE, false);
    // (The server is reached again before the call fails: the mutes that
    // follow are written.)
    drop(calls);
    drop(unmute);

    wait_for("both muted", || sandbox.muted(&mic) == Some(true) && sandbox.muted(&source) == Some(true));
}

/// The same, the service asked to quit while the sound server does not
/// answer the first of those mutes. The source's came first, and the
/// microphone's was not kept for the next service, whose source was open.
#[test]
#[ignore = "live: holds a call to a private Pulse server while the service quits"]
fn a_mute_in_doubt_is_kept_for_the_next_service() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let mut voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));
    assert!(sandbox.wpctl(&["set-mute", &mic, "1"]).status.success());
    wait_for("the source muted as its microphone is", || sandbox.muted(&source) == Some(true));
    sandbox.boost("mic", 3.0);
    wait_for("the service to say the boost", || sandbox.status().boost_db == 3.0);

    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &mic, "0"]).status.success());
    drop(calls.next_mute("the source's unmute", NODE, false));
    let held = calls.next_muting("the first of the mutes that follow");
    voice.signal(libc::SIGTERM);
    wait_for("the service to end", || voice.0.try_wait().unwrap().is_some());
    assert!(calls.gate.accept().is_err(), "the service made another call before it ended");
    drop(held);
    drop(calls);

    let _voice = sandbox.voice();
    graph.wait("the next service's source", || graph.objects.borrow().processed_sources == 2 && sandbox.status().running);
    wait_for("both muted", || sandbox.muted(&mic) == Some(true) && graph.node(NODE).is_some_and(|source| sandbox.muted(&source.to_string()) == Some(true)));
}

/// The service, the person speaking into its microphone and an app that
/// records from the default one, the processed source.
fn recorded(sandbox: &Sandbox, graph: &Graph) -> (App, impl Sized + use<>) {
    let voice = graph.tone(Rc::new(Cell::new(0.5)));
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));
    let app = graph.app();
    graph.wait("the app to record from the source", || !graph.links(NODE, "test-app").is_empty());
    (app, voice)
}

/// A person who had muted was heard as soon as voice processing was turned
/// off: only the source was muted, the sound server not having taken the
/// microphone's mute, and the app went on from the microphone itself.
#[test]
#[ignore = "live: records from a private graph while voice processing is turned off"]
fn turned_off_leaves_a_muted_microphone_muted() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (app, _speaks) = recorded(&sandbox, &graph);
    let calls = graph.mute_not_taken(&sandbox, &app, "mic");

    sandbox.set("enabled=off");
    // (The read to leave by, which fails.)
    drop(calls.next("the service's next call, turned off"));
    drop(calls);
    graph.wait("the source gone", || graph.node(NODE).is_none());
    graph.hears_nothing(&app, "mic");
    let mic = graph.node("mic").unwrap().to_string();
    assert_eq!((sandbox.muted(&mic), sandbox.default_source().as_deref()), (Some(true), Some("mic")));
}

/// The same for a service asked to quit, as olo-session does at its end.
#[test]
#[ignore = "live: records from a private graph while the service quits"]
fn a_service_that_quits_leaves_a_muted_microphone_muted() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let mut voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (app, _speaks) = recorded(&sandbox, &graph);
    drop(graph.mute_not_taken(&sandbox, &app, "mic"));

    voice.signal(libc::SIGTERM);
    wait_for("the service to end", || voice.0.try_wait().unwrap().is_some());
    graph.hears_nothing(&app, "mic");
    assert_eq!(sandbox.muted(&graph.node("mic").unwrap().to_string()), Some(true));
    assert!(!sandbox.kept_names().exists(), "a mute that is settled is kept for the next service");
}

/// The device watcher lost its connection to the sound server, which it
/// makes again after three seconds. A person who muted the source meanwhile
/// and turned voice processing off was heard: with no device list the
/// service left without a read, though the server answered every call.
#[test]
#[ignore = "live: records from a private graph while the device watcher is cut off"]
fn a_mute_the_device_watcher_missed_is_kept_when_turned_off() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let watcher = sandbox.watcher();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (app, _speaks) = recorded(&sandbox, &graph);
    graph.wait("the app to hear the person", || app.heard.last.get() > 0.1);

    watcher.cut();
    watcher.missed(&sandbox);
    assert!(sandbox.wpctl(&["set-mute", &graph.node(NODE).unwrap().to_string(), "1"]).status.success());
    graph.wait("the app to hear nothing", || app.heard.last.get() < QUIET);
    app.heard.loudest.set(0.0);
    sandbox.set("enabled=off");
    graph.wait("the source gone", || graph.node(NODE).is_none());
    graph.hears_nothing(&app, "mic");
    assert_eq!(sandbox.muted(&graph.node("mic").unwrap().to_string()), Some(true));
}

/// The same for a mute the sound server had not taken, and a service asked
/// to quit: it waited for a device list until its time was over, and never
/// wrote the mute again.
#[test]
#[ignore = "live: records from a private graph while the device watcher is cut off"]
fn a_service_that_quits_writes_its_mute_with_no_device_list() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let watcher = sandbox.watcher();
    let mut voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    let (app, _speaks) = recorded(&sandbox, &graph);
    let calls = graph.mute_not_taken(&sandbox, &app, "mic");

    watcher.cut();
    drop(calls);
    watcher.missed(&sandbox);
    voice.signal(libc::SIGTERM);
    wait_for("the service to end", || voice.0.try_wait().unwrap().is_some());
    graph.hears_nothing(&app, "mic");
    assert_eq!(sandbox.muted(&graph.node("mic").unwrap().to_string()), Some(true));
}

/// Asked to quit while the sound server does not answer, the service ends
/// before olo-session ends it, and does not wait for call after call, nor
/// for whoever reads its log. The microphone's mute is not written then:
/// the next service writes it.
#[test]
#[ignore = "live: holds a call to a private Pulse server while the service quits"]
fn the_next_service_writes_a_mute_the_last_one_could_not() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let log = Unread::new(&sandbox);
    let mut voice = Process(sandbox.command(VOICE).arg("--service").stderr(log.writer()).spawn().expect("start the voice service"));
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));

    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    let held = calls.next_mute("the microphone's mute", "mic", true);
    log.fill();
    voice.signal(libc::SIGTERM);
    wait_for("the service to end", || voice.0.try_wait().unwrap().is_some());
    assert!(voice.0.wait().unwrap().success(), "the service was ended, or failed");
    assert!(calls.gate.accept().is_err(), "the service made another call before it ended");
    drop(held);
    drop(calls);
    assert_eq!(sandbox.muted(&mic), Some(false), "nothing wrote the mute");

    let _voice = sandbox.voice();
    graph.wait("the next service's source", || graph.objects.borrow().processed_sources == 2 && sandbox.status().running);
    wait_for("both muted", || sandbox.muted(&mic) == Some(true) && graph.node(NODE).is_some_and(|source| sandbox.muted(&source.to_string()) == Some(true)));
    wait_for("nothing left to keep", || !sandbox.kept_names().exists());
}

/// The same after an upgrade, which had it worse: the new service took the
/// microphone's own state, not muted, for the source's, and the person's
/// mute was undone for good. It waits now, and says so to olo-session. A
/// new version that cannot be started leaves the service as it was.
#[test]
#[ignore = "live: records from a private graph while the service's program is replaced"]
fn an_upgrade_leaves_a_muted_microphone_muted() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let voice = sandbox.voice_logged(&sandbox.program(Path::new(VOICE)));
    let waits = sandbox.path().join("olo-upgrade-waits").join(voice.0.id().to_string());
    let graph = Graph::connect(&sandbox);
    let (app, _speaks) = recorded(&sandbox, &graph);
    let calls = graph.mute_not_taken(&sandbox, &app, "mic");

    // (Not a program: the settings.)
    sandbox.program(&sandbox.path().join("voice-settings.json"));
    voice.signal(libc::SIGURG);
    drop(calls.next("the service's next call, upgraded"));
    wait_for("the service to say that the new version waits", || waits.exists());
    drop(calls);
    sandbox.not_upgraded(1);
    assert!(!waits.exists());
    graph.hears_nothing(&app, NODE);
    assert_eq!(graph.objects.borrow().processed_sources, 1, "the source it had");

    // The microphone is muted now: nothing to wait for.
    sandbox.program(Path::new(VOICE));
    voice.signal(libc::SIGURG);
    graph.wait("the new version's source", || graph.objects.borrow().processed_sources == 2 && graph.node(NODE).is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the new source, muted and the default", || sandbox.muted(&source) == Some(true) && sandbox.default_source().as_deref() == Some(NODE));
    graph.hears_nothing(&app, NODE);
    assert_eq!(sandbox.muted(&mic), Some(true));
    assert!(!waits.exists());
}

/// After a new version that could not be started, the service still counted
/// the read it was to leave by. The person muted the source, the upgrade
/// was tried again before anything else woke the service, and it left with
/// no new read: the mute was lost. Such a service still quits as any other.
#[test]
#[ignore = "live: stops a private Pulse server between two upgrades that fail"]
fn a_mute_after_an_upgrade_that_failed_is_kept() {
    let sandbox = Sandbox::new("calls");
    let (pulse, _wireplumber, _pipewire) = sandbox.server();
    let mut voice = sandbox.voice_logged(&sandbox.program(Path::new(VOICE)));
    let waits = sandbox.path().join("olo-upgrade-waits").join(voice.0.id().to_string());
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source at full volume, not muted", || {
        sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0) && sandbox.muted(&source) == Some(false)
    });

    // (Not a program: the settings. The first read to leave by fails, so
    // that the service says that it waits.)
    sandbox.program(&sandbox.path().join("voice-settings.json"));
    let upgraded = || {
        let calls = sandbox.pulse_calls();
        voice.signal(libc::SIGURG);
        drop(calls.next("the service's next call, upgraded"));
        wait_for("the service to say that the new version waits", || waits.exists());
    };
    upgraded();
    sandbox.not_upgraded(1);

    // The device watcher tells nothing of the mute.
    let held = pulse.paused();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    upgraded();
    drop(held);
    wait_for("the microphone muted", || sandbox.muted(&mic) == Some(true));
    sandbox.not_upgraded(2);
    assert!(!waits.exists());
    assert_eq!((sandbox.muted(&source), graph.objects.borrow().processed_sources), (Some(true), 1));

    voice.signal(libc::SIGTERM);
    wait_for("the service to end", || voice.0.try_wait().unwrap().is_some());
    assert!(voice.0.wait().unwrap().success(), "the service was ended, or failed");
    assert!(!sandbox.path().join("olo-voice.json").exists(), "it left its state behind");
}

/// The program an upgrade puts in the service's place may take its signals
/// another way, or none. One that started with those the service holds
/// back held back too could not be stopped.
#[test]
#[ignore = "live: replaces the service's program with another"]
fn the_program_an_upgrade_starts_can_be_stopped() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let mut voice = sandbox.voice_from(&sandbox.program(Path::new(VOICE)));
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);

    let started = sandbox.path().join("started");
    sandbox.program(&sandbox.script("#!/bin/sh\n: > \"$XDG_RUNTIME_DIR/started\"\nexec sleep 60\n"));
    voice.signal(libc::SIGURG);
    wait_for("the program to start", || started.exists());
    voice.signal(libc::SIGTERM);
    wait_for("the program to end", || voice.0.try_wait().unwrap().is_some());
    assert_eq!(voice.0.wait().unwrap().signal(), Some(libc::SIGTERM));
}

/// Asked to quit while it read the devices to start again as the new
/// version, the service started that all the same, and the new one, which
/// knew nothing of it, ran on.
#[test]
#[ignore = "live: holds a call to a private Pulse server while the service is upgraded"]
fn a_service_asked_to_quit_during_its_upgrade_quits() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let mut voice = sandbox.voice_from(&sandbox.program(Path::new(VOICE)));
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume, not muted", || {
        sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0) && sandbox.muted(&source) == Some(false)
    });

    sandbox.program(Path::new(VOICE));
    let calls = sandbox.pulse_calls();
    voice.signal(libc::SIGURG);
    let read = calls.next("the read to leave by");
    voice.signal(libc::SIGTERM);
    let _read = calls.pass(read);
    wait_for("the service to end", || voice.0.try_wait().unwrap().is_some());
    assert!(voice.0.wait().unwrap().success(), "the service was ended, or failed");
}

/// The file of the mutes to be written could not be: the disk was full.
/// With no engine an upgrade waits for nothing, and the new version took
/// the microphone's own state, not muted, for the source's.
#[test]
#[ignore = "live: replaces the service's program with its engine ended"]
fn an_upgrade_hands_on_a_mute_no_file_could_keep() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    // (A folder in its place, for the whole test: no file can be put there,
    // and the name can only have been handed on.)
    fs::create_dir(sandbox.kept_names()).unwrap();
    let voice = sandbox.voice_from(&sandbox.program(Path::new(VOICE)));
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));

    let new = fs::metadata(sandbox.program(Path::new(VOICE))).unwrap().ino();
    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    drop(calls.next_mute("the microphone's mute", "mic", true));
    let engine = graph.objects.borrow().source_client.unwrap();
    graph.registry.destroy_global(engine).into_result().unwrap();
    wait_for("the engine to end", || !sandbox.status().running);
    voice.signal(libc::SIGURG);
    // (The old one writes the mute again meanwhile, and must not reach the
    // server.)
    wait_for("the new version to run", || {
        while calls.gate.accept().is_ok() {}
        fs::metadata(format!("/proc/{}/exe", voice.0.id())).is_ok_and(|exe| exe.ino() == new)
    });
    drop(calls);
    graph.wait("the new version's source", || graph.objects.borrow().processed_sources >= 2 && graph.node(NODE).is_some() && sandbox.status().running);
    wait_for("both muted", || sandbox.muted(&mic) == Some(true) && graph.node(NODE).is_some_and(|source| sandbox.muted(&source.to_string()) == Some(true)));
}

/// What an upgrade hands on is all there is to settle. A name still in the
/// file, which could not be removed when its mute was settled, muted a
/// microphone a person had unmuted since: at once, or, from a file that
/// could not be read, at a later start. Only a service that had not read
/// the file itself has it read, but for the microphones it decided for. And
/// the file has what was handed on before the sound server is asked for
/// anything: a service ended while it waited for that answer had kept
/// nothing.
#[test]
#[ignore = "live: starts the service on a private graph as an upgrade does"]
fn a_service_starts_from_what_the_last_one_handed_on() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let graph = Graph::connect(&sandbox);
    graph.wait("the microphone", || graph.node("mic").is_some());
    // (The service first in what comes back: it has ended before its call is
    // let go, and has muted nothing.)
    let started = |names: &[&str], unread: Option<&[&str]>| {
        let calls = sandbox.pulse_calls();
        let voice = sandbox.voice_handed(names, unread);
        let call = calls.next("the service's first call");
        ((voice, call, calls), sandbox.names())
    };
    let (service, names) = started(&["mic", "unplugged"], None);
    assert_eq!(names, Some(vec!["mic".into(), "unplugged".into()]), "handed two names");
    drop(service);
    let (service, names) = started(&[], Some(&["mic"]));
    assert_eq!(names, Some(vec!["unplugged".into()]), "handed on that the file was not read, and the microphone decided for");
    drop(service);
    let (service, names) = started(&[], None);
    assert_eq!(names, None, "handed no name");
    drop(service);
    sandbox.keep_unreadable();
    let ((_voice, call, calls), names) = started(&[], None);
    assert_eq!(names, None, "handed no name, the file one that cannot be read");
    drop(calls);
    drop(call);

    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));
    assert_eq!(sandbox.muted(&mic), Some(false));
}

/// The file could not take a name for a while (the disk was full). The next
/// name went into it alone, before that microphone's mute was written, and
/// a service ended in that write had lost the first.
#[test]
#[ignore = "live: holds a call to a private Pulse server"]
fn a_name_the_file_could_not_take_is_not_lost_with_the_next() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    fs::create_dir(sandbox.kept_names()).unwrap();
    let _voice = sandbox.voice_handed(&["unplugged"], None);
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume, not muted", || {
        sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0) && sandbox.muted(&source) == Some(false)
    });

    sandbox.boost("mic", 3.0);
    wait_for("the service to say the boost", || sandbox.status().boost_db == 3.0);

    // (Room for the file while the service reads the devices: at the end
    // of a pass it would write the name it has.)
    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    let read = calls.next("the read of the mute");
    fs::remove_dir(sandbox.kept_names()).unwrap();
    let _read = calls.pass_one(read);
    let _held = calls.next_mute("the microphone's mute", "mic", true);
    assert_eq!(sandbox.names(), Some(vec!["mic".into(), "unplugged".into()]));
}

/// A file that could not be read at the start, with nothing handed on,
/// counted as one with no names. The next name was written over those in
/// it. It is left there now until it can be read. A microphone the service
/// has decided for by then keeps what the person has chosen since.
#[test]
#[ignore = "live: drops a call to a private Pulse server"]
fn names_that_cannot_be_read_yet_are_not_lost() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    sandbox.keep_unreadable();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));

    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    drop(calls.next_mute("the microphone's mute", "mic", true));
    assert!(sandbox.unreadable(), "the next mute was written over the file");
    drop(calls);
    wait_for("both muted", || [&source, &mic].iter().all(|id| sandbox.muted(id) == Some(true)));
    assert!(sandbox.wpctl(&["set-mute", &source, "0"]).status.success());
    wait_for("neither muted", || [&source, &mic].iter().all(|id| sandbox.muted(id) == Some(false)));
    assert!(sandbox.unreadable(), "the file was written over");

    sandbox.keep(&["mic", "unplugged"]);
    // (A pass, for the service to read it in. It says the boost at the end.)
    sandbox.boost("mic", 3.0);
    wait_for("the service to say the boost", || sandbox.status().boost_db == 3.0);
    assert_eq!(sandbox.names(), Some(vec!["unplugged".into()]), "the microphone that is away is left");
    assert_eq!([&source, &mic].map(|id| sandbox.muted(id)), [Some(false); 2]);
}

/// An upgrade hands on that the file was not read, and what the service has
/// decided for since. A new version that took no names for all there are
/// would remove the file, and one not told of the microphone would mute it
/// again, which the person had unmuted.
#[test]
#[ignore = "live: replaces the service's program on a private graph"]
fn an_unread_file_is_handed_on_with_what_was_decided() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    sandbox.keep_unreadable();
    let program = sandbox.program(Path::new(VOICE));
    let voice = Process(sandbox.command(program).arg("--service").env("REAL_VOICE", VOICE).spawn().expect("start the voice service"));
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source at full volume, not muted", || {
        sandbox.default_source().as_deref() == Some(NODE) && sandbox.volume(&source) == Some(1.0) && sandbox.muted(&source) == Some(false)
    });

    // (The file can be read once the old version is gone, and before the
    // new one has begun: only what was handed on tells it of the microphone.)
    sandbox.prepared(&["mic", "unplugged"]);
    sandbox.program(&sandbox.script("#!/bin/sh\nmv -T -- \"$XDG_RUNTIME_DIR/names.new\" \"$XDG_RUNTIME_DIR/olo-voice-mutes.json\" && exec \"$REAL_VOICE\" \"$@\"\n"));
    voice.signal(libc::SIGURG);
    graph.wait("the new version's source", || graph.objects.borrow().processed_sources == 2 && graph.node(NODE).is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source", || sandbox.default_source().as_deref() == Some(NODE));
    sandbox.boost("mic", 3.0);
    wait_for("the service to say the boost", || sandbox.status().boost_db == 3.0);
    assert_eq!(sandbox.names(), Some(vec!["unplugged".into()]), "the microphone that is away is left");
    assert_eq!([&source, &mic].map(|id| sandbox.muted(id)), [Some(false); 2]);
}

/// A microphone unplugged before its mute was written came back not muted,
/// to the service that had muted its source and to one started since. The
/// upgrade does not wait for it either.
#[test]
#[ignore = "live: takes a microphone out of a private graph and puts it back"]
fn a_microphone_plugged_in_again_is_muted_as_it_was_left() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let graph = Graph::connect(&sandbox);
    let plug = || {
        let usb = graph.stream_with("usb", properties! { "media.class" => "Audio/Source" }, Direction::Output, |stream, _| drop(stream.dequeue_buffer()));
        graph.wait("the microphone plugged in", || graph.node("usb").is_some());
        (usb, graph.node("usb").unwrap().to_string())
    };
    // (Chosen before the service runs, which makes its own source the
    // default at every choice: a choice made beside that write can be lost.)
    let (usb, id) = plug();
    assert!(sandbox.wpctl(&["set-default", &id]).status.success());
    wait_for("the microphone chosen", || sandbox.default_source().as_deref() == Some("usb"));
    let voice = sandbox.voice_from(&sandbox.program(Path::new(VOICE)));
    graph.wait("the processed source", || graph.node(NODE).is_some() && sandbox.status().running);
    let source = graph.node(NODE).unwrap().to_string();
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && [&source, &id].iter().all(|id| sandbox.muted(id) == Some(false)));

    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    drop(calls.next_mute("the microphone's mute", "usb", true));
    drop(usb);
    graph.wait("the microphone unplugged", || graph.node("usb").is_none());
    drop(calls);
    wait_for("the other microphone in use", || sandbox.status().microphone.as_deref() == Some("mic"));
    sandbox.program(Path::new(VOICE));
    voice.signal(libc::SIGURG);
    graph.wait("the new version's source", || graph.objects.borrow().processed_sources == 2 && graph.node(NODE).is_some() && sandbox.status().running);

    // (The only microphone left is the one the service listens to.)
    let (_usb, id) = plug();
    graph.registry.destroy_global(graph.node("mic").unwrap()).into_result().unwrap();
    wait_for("both muted", || sandbox.muted(&id) == Some(true) && graph.node(NODE).is_some_and(|source| sandbox.muted(&source.to_string()) == Some(true)));
}

/// The engine ended by itself (the sound server closed its connection) with
/// the microphone's mute not taken, and voice processing was turned off
/// before there was another one: nothing wrote that mute any more.
#[test]
#[ignore = "live: closes the engine's connection to a private graph"]
fn a_mute_is_written_after_the_engine_ended() {
    let sandbox = Sandbox::new("calls");
    let _server = sandbox.server();
    let _voice = sandbox.voice();
    let graph = Graph::connect(&sandbox);
    graph.wait("the processed source and microphone", || graph.node(NODE).is_some() && graph.node("mic").is_some() && sandbox.status().running);
    let (source, mic) = (graph.node(NODE).unwrap().to_string(), graph.node("mic").unwrap().to_string());
    wait_for("the default processed source, not muted", || sandbox.default_source().as_deref() == Some(NODE) && sandbox.muted(&source) == Some(false));

    let calls = sandbox.pulse_calls();
    assert!(sandbox.wpctl(&["set-mute", &source, "1"]).status.success());
    drop(calls.next_mute("the microphone's mute", "mic", true));
    let engine = graph.objects.borrow().source_client.unwrap();
    graph.registry.destroy_global(engine).into_result().unwrap();
    wait_for("the engine to end", || !sandbox.status().running);
    sandbox.set("enabled=off");
    drop(calls);
    wait_for("the microphone muted", || sandbox.muted(&mic) == Some(true));
    graph.wait("no source left", || graph.node(NODE).is_none());
}
