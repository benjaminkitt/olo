//! Exercise the service against a private PipeWire and WirePlumber graph.

#[path = "../../../tools/dev/test_dir.rs"]
#[allow(dead_code)]
mod test_dir;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use olo_protocol::voice::{NODE, State};
use pipewire as pw;
use pw::properties::properties;
use pw::spa::{self, utils::Direction};

const VOICE: &str = env!("CARGO_BIN_EXE_olo-voice");
const MIC: &str = "olo_voice.microphone";
const ECHO: &str = "olo_voice.echo_reference";
const HANG_GUARD: Duration = Duration::from_secs(12);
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

    fn command(&self, name: &str) -> Command {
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
        Process(self.command(VOICE).arg("--service").spawn().expect("start the voice service"))
    }

    fn status(&self) -> State {
        fs::read(self.path().join("olo-voice.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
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
        let mut call = None;
        wait_until(deadline, what, || {
            call = self.gate.accept().ok().map(|(stream, _)| stream);
            call.is_some()
        });
        let call = call.unwrap();
        call.set_nonblocking(false).unwrap();
        call
    }

    /// The service's next call that mutes or unmutes a source, held at
    /// that request, the service waiting for its answer. It must be the one
    /// that has `name` muted or not. The service reads the devices before
    /// it writes a mute: the calls that come first are passed on to the
    /// server, and so is what this one asks before the mute (who it is, and
    /// its name). One hang guard is for all of them.
    fn next_mute(&self, what: &str, name: &str, muted: bool) -> Held {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            // (A wait looks at the clock only when it has to wait. A
            // service that calls without end is always ready.)
            assert!(Instant::now() < deadline, "timed out waiting for {what}: the service made only other calls");
            let call = self.next_by(deadline, what);
            let server = UnixStream::connect(&self.aside).unwrap();
            // (Nothing listens to how the answers ended.)
            drop(relay(server.try_clone().unwrap(), call.try_clone().unwrap()));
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
                    if let Some(asked) = source_mute(&payload) {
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
                let held = Held { call, server };
                assert_eq!(asked, (name.to_owned(), muted), "the source the service asked to have muted or not, waiting for {what}");
                return held;
            }
        }
    }

    /// `call` passed on to the server, and every later one its own again.
    fn pass(self, call: UnixStream) -> Passed {
        let server = UnixStream::connect(&self.aside).unwrap();
        drop(self);
        Passed { asked: relay(call.try_clone().unwrap(), server.try_clone().unwrap()), answered: relay(server, call) }
    }
}

/// A call of the service's held at a request ([`Calls::next_mute`]).
/// Dropped, the call fails at once, the request never having reached the
/// server.
struct Held {
    call: UnixStream,
    server: UnixStream,
}

impl Drop for Held {
    fn drop(&mut self) {
        // (Both ends, for the relays' own handles on them.)
        let _ = self.call.shutdown(Shutdown::Both);
        let _ = self.server.shutdown(Shutdown::Both);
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
        let stream = pw::stream::StreamRc::new(
            self.core.clone(),
            name,
            properties! {
                "node.name" => name,
                "target.object" => target,
                "node.dont-reconnect" => "true",
                "media.type" => "Audio",
                "media.category" => if direction == Direction::Input { "Capture" } else { "Playback" },
            },
        )
        .unwrap();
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
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let data = &mut buffer.datas_mut()[0];
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data().and_then(|b| b.get(offset..offset + size)) else { return };
            let level = bytes.as_chunks::<4>().0.iter().map(|s| f32::from_le_bytes(*s).abs()).fold(0.0f32, f32::max);
            peak.set(peak.get().max(level));
        })
    }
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

/// The test above counts on [`relay`] to say that a call asked two things
/// and ended. A relay that took a call cut short for one that ended would
/// let that test pass with the reset written.
#[test]
fn a_relay_tells_a_call_cut_short_from_one_that_ended() {
    fn message(payload: &[u8]) -> Vec<u8> {
        let mut message = (payload.len() as u32).to_be_bytes().to_vec();
        message.extend([0xff; 4]);
        message.extend([0; 12]);
        message.extend(payload);
        message
    }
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
    drop(asking);
    let mut got = Vec::new();
    server.read_to_end(&mut got).unwrap();
    assert_eq!((ended(relay), got), (Ok(2), two.clone()));

    // The call's end in the middle of a third.
    let (mut asking, mut server, relay) = ends();
    asking.write_all(&two).unwrap();
    asking.write_all(&third[..third.len() - 3]).unwrap();
    drop(asking);
    let mut got = Vec::new();
    server.read_to_end(&mut got).unwrap();
    let ended_as = ended(relay);
    assert!(ended_as.is_err() && got == two, "a call cut short in its third message ended as {ended_as:?}, {} bytes passed on", got.len());

    // The server gone after two, before a third reaches it.
    let (mut asking, mut server, relay) = ends();
    asking.write_all(&two).unwrap();
    let mut got = vec![0; two.len()];
    server.read_exact(&mut got).unwrap();
    drop(server);
    asking.write_all(&third).unwrap();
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
