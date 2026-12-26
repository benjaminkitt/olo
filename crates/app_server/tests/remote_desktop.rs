//! Remote Desktop's private socket (#152, `remote_desktop.rs`), end to
//! end on a headless app_server: only the program allowed may take the
//! session, one at a time, and when its connection closes the computer's
//! own display comes back, locked. This test stands in for the service
//! (`OLO_REMOTE_DESKTOP_TEST_PEER` names it); a test desktop offers the
//! socket only then.

#[path = "../../../tools/dev/test_dir.rs"]
pub mod test_dir;

#[allow(dead_code)]
mod headless;
use headless::Server;

/// The Wayland client type headless's pump is written for: this test has
/// none.
pub struct Client;

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Instant,
};

use olo_protocol::{
    Event, EventKind, Reply, Request,
    remote_desktop::{self as rd, Ask, Device, Said, Size},
};

const PEER: &str = "OLO_REMOTE_DESKTOP_TEST_PEER";

struct Service {
    to: UnixStream,
    from: BufReader<UnixStream>,
}

impl Service {
    fn connect(server: &Server) -> Service {
        let path = rd::socket(&server.dir.path().join("r"), "wayland-1");
        let to = UnixStream::connect(&path).unwrap_or_else(|e| panic!("connect to {}: {e}", path.display()));
        to.set_read_timeout(Some(server.deadline.saturating_duration_since(Instant::now()))).unwrap();
        let from = BufReader::new(to.try_clone().unwrap());
        Service { to, from }
    }

    fn ask(&mut self, ask: &Ask) {
        let mut line = serde_json::to_vec(ask).unwrap();
        line.push(b'\n');
        self.to.write_all(&line).unwrap();
    }

    /// The next thing app_server says; None once it has closed the
    /// connection.
    fn said(&mut self) -> Option<Said> {
        let mut line = String::new();
        let n = self.from.read_line(&mut line).expect("hit the hang guard waiting for app_server");
        (n > 0).then(|| serde_json::from_str(&line).unwrap())
    }
}

/// A display: its name, its mode's size, its scale.
type Display = (String, Option<(i32, i32)>, f64);

fn displays(server: &Server) -> Vec<Display> {
    let Reply::Outputs { outputs } = server.request(&Request::Outputs) else { panic!("no outputs") };
    outputs.into_iter().map(|o| (o.name, o.current_mode.map(|m| (m.width, m.height)), o.scale)).collect()
}

fn locked(server: &Server) -> bool {
    let Reply::Power { status } = server.request(&Request::PowerStatus) else { panic!("no power status") };
    status.locked
}

// Security invariant 8: another program can't add REMOTE-1 or hold off
// the computer's input, and the service can't be connected twice.
// Invariant 7: when its connection closes, the session is locked and
// the computer's own display back.
#[test]
fn only_the_service_takes_the_session_and_closing_gives_it_back_locked() {
    let other = Server::start_with(&[(PEER, "/usr/libexec/olo-remote-desktop")]);
    let mut stranger = Service::connect(&other);
    assert!(matches!(stranger.said(), Some(Said::Refused { .. })), "another program is refused");
    assert_eq!(stranger.said(), None, "and let go of");
    assert_eq!(displays(&other).len(), 1);
    drop(other);

    let me = std::env::current_exe().unwrap();
    let server = Server::start_with(&[(PEER, me.to_str().unwrap())]);
    let mut service = Service::connect(&server);
    let size = Size { width: 1600, height: 1000, scale: 1.25 };
    service.ask(&Ask::Enter { device: Device { name: "sam-macbook".into(), network: "Tailscale".into() }, size });
    assert_eq!(service.said(), Some(Said::Entered { size }));
    assert_eq!(service.said(), Some(Said::Locked { locked: true }));
    assert_eq!(displays(&server), [(rd::OUTPUT.to_owned(), Some((1600, 1000)), 1.25)]);
    assert!(locked(&server));

    let mut second = Service::connect(&server);
    assert!(matches!(second.said(), Some(Said::Refused { .. })), "a second connection is refused");

    let mut events = server.ipc();
    events.subscribe_to(&[EventKind::Outputs]).unwrap();
    drop(service);
    for event in events.into_subscribed_events() {
        let Event::OutputsChanged { outputs } = event.expect("hit the hang guard waiting for the display to come back") else { continue };
        if outputs.iter().all(|o| o.name != rd::OUTPUT) {
            assert_eq!(outputs.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["HEADLESS-1"]);
            break;
        }
    }
    assert!(locked(&server), "the computer's own display comes back locked");
}

/// A Wayland round trip on `stream`, in the wire format itself:
/// wl_display.sync, then the callback's done. False: the connection
/// closed first.
fn round_trip(stream: &mut UnixStream) -> std::io::Result<bool> {
    use std::io::Read;
    // wl_display (1), sync (opcode 0, 12 bytes), its callback new id 2.
    let sync: Vec<u8> = [1u32, 12 << 16, 2].iter().flat_map(|w| w.to_ne_bytes()).collect();
    stream.write_all(&sync)?;
    loop {
        let mut head = [0u8; 8];
        if let Err(e) = stream.read_exact(&mut head) {
            return if e.kind() == std::io::ErrorKind::UnexpectedEof { Ok(false) } else { Err(e) };
        }
        let id = u32::from_ne_bytes(head[..4].try_into().unwrap());
        let word = u32::from_ne_bytes(head[4..].try_into().unwrap());
        let mut body = vec![0u8; (word >> 16) as usize - 8];
        stream.read_exact(&mut body)?;
        if id == 2 && word & 0xffff == 0 {
            return Ok(true);
        }
    }
}

/// At the login screen app_server listens on the socket `olo-login`
/// gave it (`OLO_REMOTE_DESKTOP_FD`) and hands the service a Wayland
/// connection of the login screen's own to capture it with, as the
/// first line's descriptor. That connection ends when the service's
/// does, so nothing holds the login screen after the device has gone.
#[test]
fn the_login_screen_hands_the_service_a_capture_connection_that_ends_with_it() {
    use std::os::{fd::AsRawFd, unix::net::UnixListener};
    let dir = test_dir::with_limit("rdl.", 78);
    let path = dir.path().join("remote-greeter.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let fd = listener.as_raw_fd();
    // (Inherited by the app_server started next, as olo-login's is.)
    // SAFETY: a descriptor of ours.
    unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
    let me = std::env::current_exe().unwrap();
    let server = Server::start_with(&[("OLO_GREETER", "1"), (rd::LISTEN_FD_ENV, &fd.to_string()), (PEER, me.to_str().unwrap())]);
    drop(listener);

    let control = UnixStream::connect(&path).unwrap();
    control.set_read_timeout(Some(server.deadline.saturating_duration_since(Instant::now()))).unwrap();
    let (line, capture) = rd::read_line_with_fd(&control, 4096).expect("hit the hang guard waiting for app_server");
    assert_eq!(serde_json::from_slice::<Said>(&line).unwrap(), Said::Capture);
    let mut capture = UnixStream::from(capture.expect("a connection with the line"));
    capture.set_read_timeout(Some(server.deadline.saturating_duration_since(Instant::now()))).unwrap();
    assert!(round_trip(&mut capture).expect("hit the hang guard on the capture connection"), "the capture connection isn't the login screen's Wayland");

    drop(control);
    // (What app_server still had to say, then the end.)
    let mut rest = Vec::new();
    match std::io::Read::read_to_end(&mut capture, &mut rest) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => panic!("the capture connection outlived the service's (hit the hang guard): {e}"),
    }
}

#[test]
#[ignore = "live: Remote Desktop with limited memory for the headless screen"]
fn a_device_cannot_take_a_display_the_server_cannot_draw() {
    let me = std::env::current_exe().unwrap();
    let start = || Server::start_with(&[(PEER, me.to_str().unwrap()), ("MALLOC_ARENA_MAX", "1")]);
    let enter = |size| Ask::Enter { device: Device { name: "Viewer".into(), network: "Test".into() }, size };
    let large = Size { width: 3840, height: 2160, scale: 1.0 };
    let small = Size { width: 1280, height: 800, scale: 1.0 };
    for resize in [false, true] {
        let server = start();
        let mut service = Service::connect(&server);
        if resize {
            service.ask(&enter(small));
            assert_eq!(service.said(), Some(Said::Entered { size: small }));
            assert_eq!(service.said(), Some(Said::Locked { locked: true }));
        }
        let before = displays(&server);
        let request = if resize { Ask::Resize { size: large } } else { enter(large) };
        let answer = server.with_memory_limit(12, || {
            service.ask(&request);
            service.said()
        });
        assert!(matches!(answer, Some(Said::Refused { .. })), "{request:?} got {answer:?}");
        assert_eq!(displays(&server), before);
        assert!(locked(&server));
    }
}

#[test]
#[ignore = "live: a burst of Remote Desktop resizes"]
fn a_device_can_resize_repeatedly_with_room_for_only_a_few_frames() {
    let me = std::env::current_exe().unwrap();
    let server = Server::start_with(&[(PEER, me.to_str().unwrap()), ("MALLOC_ARENA_MAX", "1")]);
    let mut service = Service::connect(&server);
    let size = Size { width: 1280, height: 800, scale: 1.0 };
    service.ask(&Ask::Enter { device: Device { name: "Viewer".into(), network: "Test".into() }, size });
    assert_eq!(service.said(), Some(Said::Entered { size }));
    assert_eq!(service.said(), Some(Said::Locked { locked: true }));
    let sizes = (0..16).map(|n| Size { width: 2700 + n * 2, height: 1760, scale: 1.0 });
    let batch: String = sizes.clone().map(|size| serde_json::to_string(&Ask::Resize { size }).unwrap() + "\n").collect();
    let before = server.address_space("VmPeak");
    service.to.write_all(batch.as_bytes()).unwrap();
    for size in sizes {
        assert_eq!(service.said(), Some(Said::Resized { size }));
    }
    let grown = (server.address_space("VmPeak") - before) >> 20;
    // Each picture takes 18 MiB. Keeping them all takes over 280 MiB.
    assert!(grown < 128, "16 resizes took {grown} MiB");
}
