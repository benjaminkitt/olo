//! Exercise the service against a private PipeWire and WirePlumber graph.

#[path = "../../../tools/dev/test_dir.rs"]
#[allow(dead_code)]
mod test_dir;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::rc::Rc;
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

struct Sandbox(tempfile::TempDir);

impl Sandbox {
    fn new(mode: &str) -> Self {
        let dir = test_dir::with_limit("voice-", 83);
        let path = dir.path();
        let config = path.join("wireplumber/wireplumber.conf.d");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("test.conf"), WIREPLUMBER).unwrap();
        fs::write(path.join("pipewire.conf"), PIPEWIRE).unwrap();
        fs::write(path.join("voice-settings.json"), serde_json::json!({"mode": mode, "echo_cancellation": true, "noise": "off", "normalize": false}).to_string()).unwrap();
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

    fn voice(&self) -> Process {
        Process(self.command(VOICE).arg("--service").spawn().expect("start the voice service"))
    }

    fn status(&self) -> State {
        fs::read(self.path().join("olo-voice.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    fn wpctl(&self, args: &[&str]) -> Output {
        self.command("timeout").args(["2s", "wpctl"]).args(args).output().expect("run wpctl on the private graph")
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

    fn state_revision(&self) -> u64 {
        fs::metadata(self.path().join("olo-voice.json")).unwrap().ino()
    }
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + HANG_GUARD;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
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
        Self { _listener: listener, objects, registry, core, loop_ }
    }

    fn wait(&self, what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + HANG_GUARD;
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {:?}", self.objects.borrow());
            self.loop_.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
        }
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
    // The round trip from this connection confirms the error was dispatched.
    voice.pause();
    client.error(pw::core::PW_ID_CORE, -libc::EPROTO, "test core error");
    let pending = graph.core.sync(0).unwrap();
    let replied = Rc::new(Cell::new(false));
    let _done = graph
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
    graph.wait("the core to dispatch the error", || replied.get());
    pipewire.pause();
    voice.signal(libc::SIGCONT);
    wait_for("stopped status after the core stops answering", || !sandbox.status().running);
    pipewire.signal(libc::SIGCONT);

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

    drop(pulse);
    let socket = sandbox.pulse_socket();
    if socket.exists() {
        fs::remove_file(&socket).unwrap();
    }
    let gate = UnixListener::bind(&socket).unwrap();
    gate.set_nonblocking(true).unwrap();
    let mut reconnect = None;
    wait_for("the device watcher to retry its connection", || {
        reconnect = gate.accept().ok();
        reconnect.is_some()
    });
    // The watcher reports the loss before it reconnects. Holding this
    // socket open keeps the replacement device list pending.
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
    fs::remove_file(socket).unwrap();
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
    let _player = graph.stream("test-tone", "talk", Direction::Output, {
        let amplitude = amplitude.clone();
        let mut phase = 0;
        move |stream, _| {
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
        }
    });

    let peak = Rc::new(Cell::new(0.0f32));
    let _reader = graph.stream("test-reader", NODE, Direction::Input, {
        let peak = peak.clone();
        move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let data = &mut buffer.datas_mut()[0];
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data().and_then(|b| b.get(offset..offset + size)) else { return };
            let level = bytes.as_chunks::<4>().0.iter().map(|s| f32::from_le_bytes(*s).abs()).fold(0.0f32, f32::max);
            peak.set(peak.get().max(level));
        }
    });

    graph.wait("the original signal through the processed source", || peak.get() > 0.08 && !graph.links("mic", MIC).is_empty());
    graph.wait("the echo reference from the speakers", || !graph.echo_links().is_empty());
    let echo_links = graph.echo_links();
    for (level, threshold, hold_linking) in [(0.28, 0.20, false), (0.58, 0.40, true)] {
        let links = graph.links("mic", MIC);
        assert!(!links.is_empty());
        let streams = graph.objects.borrow().microphone_streams;
        if hold_linking {
            wireplumber.pause();
        }
        for &link in &links {
            graph.registry.destroy_global(link).into_result().unwrap();
        }
        graph.wait("removal of the old capture links", || links.iter().all(|id| !graph.objects.borrow().links.contains_key(id)));
        if hold_linking {
            // The first replacement cannot link while WirePlumber is stopped.
            // The reader and the published source are still connected.
            graph.wait("another capture after the first replacement stalls", || graph.objects.borrow().microphone_streams >= streams + 2);
            wireplumber.signal(libc::SIGCONT);
        }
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
