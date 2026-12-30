//! What a program says first is heard, and one that says nothing holds
//! nobody up.
//!
//! A client sends its `Hello` in the same write as the end of its
//! handshake. The bus used to listen for a peer's messages only after
//! its connection had begun to read them, so a `Hello` was sometimes
//! dropped and its sender waited for ever (the bus's own services'
//! client among them: such a bus never said "ready"); and it kept the
//! list of peers locked while a program was still saying who it was, so
//! one that connected and went quiet stopped all the others. And it sent
//! a signal to everyone with the lists locked, so one program that had
//! stopped reading stopped them too.

mod common;

use std::{
    io::{BufRead as _, BufReader, Write as _},
    os::unix::{fs::MetadataExt as _, net::UnixStream},
    sync::mpsc,
    time::Duration,
};

use common::bus;
use zbus::blocking::connection::Builder;

struct AddressTest(std::path::PathBuf);

impl AddressTest {
    fn new() -> Self {
        let reserved = common::socket("room-for-an-escaped-socket");
        Self(std::path::Path::new(&reserved).parent().unwrap().to_owned())
    }

    fn start(&self, address: &str) -> (common::Bus, bool) {
        common::start_at(self.0.join("unused").to_str().unwrap().to_owned(), address, Duration::from_secs(20)).expect("the bus neither started nor exited")
    }
}

impl Drop for AddressTest {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stop(bus: &mut common::Bus) {
    assert!(bus.0.try_wait().unwrap().is_none());
    // SAFETY: the private child has not been reaped, so its PID cannot be reused.
    assert_eq!(unsafe { libc::kill(bus.0.id() as i32, libc::SIGTERM) }, 0);
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while bus.0.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < until, "the private bus did not stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(bus.0.wait().unwrap().success());
}

#[cfg(target_os = "linux")]
#[test]
fn private_bus_accepts_abstract_names() {
    use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};

    let dir = AddressTest::new();
    let name = format!("olo-test-bus-{:016x}", fastrand::u64(..));
    let (mut child, ready) = dir.start(&format!("unix:abstract={name}%20test"));
    assert!(ready, "the abstract bus did not start");
    let addr = SocketAddr::from_abstract_name(format!("{name} test").as_bytes()).unwrap();
    UnixStream::connect_addr(&addr).unwrap();
    stop(&mut child);
}

#[test]
fn private_bus_decodes_the_socket_name_once() {
    let dir = AddressTest::new();
    let socket = dir.0.join("my bus,%20");
    let literal = dir.0.join("my%20bus%2C%2520");
    std::fs::write(&literal, "keep").unwrap();
    let (mut child, ready) = dir.start(&format!("unix:path={},guid=0123456789abcdef0123456789abcdef", literal.display()));
    assert!(ready, "the escaped bus did not start");
    UnixStream::connect(&socket).unwrap();
    stop(&mut child);
    assert!(!socket.exists());
    assert_eq!(std::fs::read(literal).unwrap(), b"keep");
}

#[test]
fn private_bus_leaves_an_occupied_name_alone() {
    use std::os::unix::net::UnixListener;

    for live in [false, true] {
        let dir = AddressTest::new();
        let socket = dir.0.join("bus");
        let _listener = if live {
            Some(UnixListener::bind(&socket).unwrap())
        } else {
            std::fs::write(&socket, "keep").unwrap();
            None
        };
        let before = std::fs::symlink_metadata(&socket).unwrap();
        let (_child, ready) = dir.start(&format!("unix:path={}", socket.display()));
        assert!(!ready, "the bus replaced an occupied name");
        assert_eq!(std::fs::symlink_metadata(&socket).unwrap().ino(), before.ino());
    }
}

#[test]
fn private_bus_recovers_a_stale_socket_and_keeps_its_replacement() {
    let dir = AddressTest::new();
    let socket = dir.0.join("bus");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let (mut child, ready) = dir.start(&format!("unix:path={}", socket.display()));
    assert!(ready, "the old bus socket blocked startup");
    std::fs::remove_file(&socket).unwrap();
    let _other = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    stop(&mut child);
    UnixStream::connect(socket).expect("the old bus removed the new listener");
}

/// Many buses started at once (each waits for its own services' client,
/// whose `Hello` it must hear), then many programs connecting to one at
/// once: every one is answered. Before, with the machine busy, one start
/// in seventy never said "ready" (measured: 2 of 192 at 32 at once, 21
/// of 768 at 128), so 384 starts all but always showed it.
#[ignore = "live: the bus, real programs"]
#[test]
fn every_hello_is_answered() {
    let within = Duration::from_secs(20);
    let mut buses = Vec::new();
    for wave in 0..6 {
        // (The wave before is ended first: 64 at once, not 128.)
        buses.clear();
        let starts: Vec<_> = (0..64).map(|i| std::thread::spawn(move || bus(&format!("start{wave}-{i}"), within))).collect();
        buses = starts.into_iter().map(|t| t.join().unwrap()).collect();
        let silent = buses.iter().filter(|b| b.is_none()).count();
        assert_eq!(silent, 0, "{silent} of 64 buses started at once never said they were ready (wave {wave})");
    }

    let (_bus, address) = buses.pop().flatten().unwrap();
    drop(buses);
    let (tx, rx) = mpsc::channel();
    let (threads, each) = (32, 12);
    for _ in 0..threads {
        let (tx, address) = (tx.clone(), address.clone());
        std::thread::spawn(move || {
            for _ in 0..each {
                let named = Builder::address(address.as_str()).unwrap().build().is_ok_and(|c| c.unique_name().is_some());
                let _ = tx.send(named);
            }
        });
    }
    drop(tx);
    let mut answered = 0;
    while answered < threads * each {
        match rx.recv_timeout(within) {
            Ok(true) => answered += 1,
            Ok(false) => panic!("a program couldn't connect"),
            Err(_) => panic!("only {answered} of {} programs were answered: the others' Hello went unheard", threads * each),
        }
    }
}

/// A program that connects and says nothing (never who it is) doesn't
/// stop another from connecting and being answered.
#[ignore = "live: the bus, real programs"]
#[test]
fn a_silent_program_holds_nobody_up() {
    let (bus, address) = bus("silent", Duration::from_secs(20)).expect("the bus never said it was ready");
    let _silent = UnixStream::connect(&bus.1).expect("connect");
    // (Its connection is the bus's to take in before the next one's.)
    std::thread::sleep(Duration::from_millis(200));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let conn = Builder::address(address.as_str()).unwrap().build();
        let _ = tx.send(conn.is_ok_and(|c| c.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetId", &()).is_ok()));
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true), "the bus answered nobody while one program stayed silent");
}

/// A program on the bus that asks for every signal and then reads
/// nothing more (stopped, hung): its end of the connection, to keep.
fn deaf_listener(socket: &str) -> UnixStream {
    let mut s = UnixStream::connect(socket).expect("connect");
    let uid: String = std::fs::metadata("/proc/self").unwrap().uid().to_string().bytes().map(|b| format!("{b:02x}")).collect();
    s.write_all(format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes()).unwrap();
    let mut ok = String::new();
    BufReader::new(s.try_clone().unwrap()).read_line(&mut ok).unwrap();
    assert!(ok.starts_with("OK "), "the handshake: {ok:?}");
    s.write_all(b"BEGIN\r\n").unwrap();
    fn call(member: &'static str) -> zbus::message::Builder<'static> {
        zbus::Message::method_call("/org/freedesktop/DBus", member).unwrap().destination("org.freedesktop.DBus").unwrap().interface("org.freedesktop.DBus").unwrap()
    }
    s.write_all(call("Hello").build(&()).unwrap().data().bytes()).unwrap();
    s.write_all(call("AddMatch").build(&("type='signal'",)).unwrap().data().bytes()).unwrap();
    s
}

/// A program that has stopped reading, with more signals for it than its
/// socket holds, doesn't stop another from connecting and being answered.
#[ignore = "live: the bus, real programs"]
#[test]
fn a_program_that_reads_nothing_holds_nobody_up() {
    let (bus, address) = bus("deaf", Duration::from_secs(20)).expect("the bus never said it was ready");
    let _deaf = deaf_listener(&bus.1);
    std::thread::sleep(Duration::from_millis(200));
    // 16 MB of signals to everyone: far more than a socket takes unread.
    let loud = Builder::address(address.as_str()).unwrap().build().unwrap();
    std::thread::spawn(move || {
        let much = "x".repeat(64 * 1024);
        for _ in 0..256 {
            if loud.emit_signal(None::<&str>, "/org/example", "org.example.Loud", "Much", &(much.as_str(),)).is_err() {
                break;
            }
        }
    });
    // (Long enough for the deaf one's socket to fill.)
    std::thread::sleep(Duration::from_secs(1));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let conn = Builder::address(address.as_str()).unwrap().build();
        let _ = tx.send(conn.is_ok_and(|c| c.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetId", &()).is_ok()));
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true), "the bus answered nobody while one program read nothing");
}

/// One that reads nothing with more waiting for it than the bus keeps
/// for anyone (64 MB) is let go, as other brokers let it go: its
/// connection ends, and the bus answers on.
#[ignore = "live: the bus, real programs"]
#[test]
fn a_program_too_far_behind_is_let_go() {
    use std::io::Read as _;

    let (bus, address) = bus("behind", Duration::from_secs(20)).expect("the bus never said it was ready");
    let mut deaf = deaf_listener(&bus.1);
    std::thread::sleep(Duration::from_millis(200));
    let loud = Builder::address(address.as_str()).unwrap().build().unwrap();
    let much = "x".repeat(1 << 20);
    for _ in 0..80 {
        loud.emit_signal(None::<&str>, "/org/example", "org.example.Loud", "Much", &(much.as_str(),)).expect("the bus stopped taking signals");
    }
    // What it is still sent, read to its end: the end comes, and before
    // all 80 MB have.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut read, mut buf) = (0usize, vec![0u8; 1 << 20]);
        while let Ok(n @ 1..) = deaf.read(&mut buf) {
            read += n;
        }
        let _ = tx.send(read);
    });
    let read = rx.recv_timeout(Duration::from_secs(30)).expect("its connection never ended");
    assert!(read < 80 << 20, "it was sent everything ({read} bytes): nothing let it go");
    let answered = loud.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetId", &());
    assert!(answered.is_ok(), "the bus stopped answering: {answered:?}");
}
