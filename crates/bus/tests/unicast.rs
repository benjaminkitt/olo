//! A signal with a destination goes to that peer alone, whatever the
//! others' match rules (the D-Bus spec's unicast signals, as dbus-daemon
//! and dbus-broker deliver them), and to the monitors; a signal without
//! one goes to everyone whose rules match. busd broadcast both: a
//! notification's `ActionInvoked`, sent to the program that posted it,
//! reached every program watching the interface.

mod common;

use std::{
    os::unix::net::{UnixListener, UnixStream},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use zbus::{
    blocking::{Connection, MessageIterator, connection::Builder},
    message,
};

const IFACE: &str = "org.olo.Test.Unicast";
const RULE: &str = "type='signal',interface='org.olo.Test.Unicast'";

/// How long one test's whole interaction with its bus may take, from its
/// first step: a connection's handshake, an `AddMatch` and `BecomeMonitor`
/// each wait on the broker.
const DEADLINE: Duration = Duration::from_secs(20);

fn bus(name: &str) -> (common::Bus, String) {
    common::bus(name, Duration::from_secs(20)).expect("the bus never said it was ready")
}

#[test]
fn a_comma_in_tmpdir_cannot_shorten_the_bus_address() {
    use std::{fs, path::Path, process::Command};

    if std::env::var_os("OLO_TEST_BUS_COMMA").is_some() {
        let path = common::socket("s");
        common::remove_socket(&path);
        assert!(!path.contains(','), "invalid socket path {path}");
        let _ = bus("s");
        return;
    }

    // The bus removes the path up to the first comma before binding.
    // Give this test its own environment and a file at that prefix.
    let prefix = common::socket("p");
    let tmp = format!("{prefix},tmp");
    fs::create_dir(&tmp).unwrap();
    fs::write(&prefix, "keep").unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_comma_in_tmpdir_cannot_shorten_the_bus_address"])
        .env("OLO_TEST_BUS_COMMA", "1")
        .env("TMPDIR", &tmp)
        .env("XDG_RUNTIME_DIR", Path::new(&prefix).parent().unwrap())
        .status()
        .unwrap();
    let kept = fs::read_to_string(&prefix);
    fs::remove_dir(tmp).unwrap();
    common::remove_socket(&prefix);
    assert_eq!(kept.unwrap(), "keep");
    assert!(child.success());
}

/// `steps`, given the bus's address, on a thread of their own, done
/// within `deadline` from their first step; the bus kept here (`owner`).
/// Past the deadline the bus is stopped (dropped: what the steps wait on
/// then fails) and the test fails. (Each test's first step had been a
/// blocking handshake, before any bound: a broker that said "ready" and
/// stalled would have held the test, and itself, for good: Astra's
/// review, 2026-11-29.)
fn within<O>(deadline: Duration, owner: O, address: String, steps: impl FnOnce(String) + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        steps(address);
        let _ = done.send(());
    });
    match finished.recv_timeout(deadline) {
        Ok(()) => {
            drop(owner);
            worker.join().expect("the steps");
        }
        // (The steps failed: their own panic, the bus stopped first.)
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            drop(owner);
            if let Err(e) = worker.join() {
                std::panic::resume_unwind(e);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            drop(owner);
            panic!("not done within {deadline:?}: its bus was stopped");
        }
    }
}

/// A test's steps on a bus of its own, under [`DEADLINE`].
fn on_bus(name: &str, steps: impl FnOnce(String) + Send + 'static) {
    let (bus, address) = bus(name);
    within(DEADLINE, bus, address, steps);
}

/// A stand-in broker that takes connections and never answers (a
/// handshake stalled, as a broker that said "ready" and then stopped
/// would leave it); stopped, it ends them, so what waits on it fails.
struct Stall {
    streams: Arc<Mutex<Vec<UnixStream>>>,
    path: String,
}

impl Stall {
    fn new(path: String) -> Stall {
        let listener = UnixListener::bind(&path).expect("the stand-in's socket");
        let streams = Arc::new(Mutex::new(Vec::new()));
        let kept = streams.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                kept.lock().unwrap().push(s);
            }
        });
        Stall { streams, path }
    }
}

impl Drop for Stall {
    fn drop(&mut self) {
        for s in self.streams.lock().unwrap().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        common::remove_socket(&self.path);
    }
}

fn connect(address: &str) -> Connection {
    Builder::address(address).unwrap().build().unwrap()
}

/// The members of this test's signals that reach `conn`, in the order
/// they come, on a thread of its own (from now: the iterator is made
/// before this returns).
fn members(conn: &Connection, rule: Option<&str>) -> mpsc::Receiver<String> {
    let messages = match rule {
        // (`for_match_rule` asks the bus for the rule before it returns.)
        Some(rule) => MessageIterator::for_match_rule(rule, conn, Some(64)).unwrap(),
        None => MessageIterator::from(conn),
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for m in messages.flatten() {
            let header = m.header();
            if m.message_type() == message::Type::Signal && header.interface().is_some_and(|i| i == IFACE) {
                let Some(member) = header.member() else { continue };
                if tx.send(member.to_string()).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

/// What `rx` is given until (and with) `last`, within a deadline.
fn until(rx: &mpsc::Receiver<String>, last: &str) -> Vec<String> {
    let mut got = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(m) => {
                let done = m == last;
                got.push(m);
                if done {
                    return got;
                }
            }
            Err(_) => panic!("{last} never came (had {got:?})"),
        }
    }
}

fn emit(sender: &Connection, destination: Option<&str>, member: &str) {
    sender.emit_signal(destination, "/org/olo/Test", IFACE, member, &()).unwrap();
}

#[test]
fn a_signal_with_a_destination_reaches_only_that_peer() {
    on_bus("unicast", |address| {
        // Two independent clients, both asking for every signal of the
        // interface; the addressed one also has a well-known name.
        let addressed = Builder::address(address.as_str()).unwrap().name("org.olo.Test.Addressed").unwrap().build().unwrap();
        let other = connect(&address);
        let to_addressed = members(&addressed, Some(RULE));
        let to_other = members(&other, Some(RULE));
        let unique = addressed.unique_name().unwrap().to_string();

        let sender = connect(&address);
        emit(&sender, Some(&unique), "ByUniqueName");
        emit(&sender, Some("org.olo.Test.Addressed"), "ByWellKnownName");
        emit(&sender, Some("org.olo.Test.Nobody"), "ToNobody");
        // The barrier: the sender's messages are routed in order, and each
        // peer's queue is written in order, so a directed signal sent to the
        // wrong peer would come before this broadcast.
        emit(&sender, None, "Everyone");

        assert_eq!(until(&to_addressed, "Everyone"), ["ByUniqueName", "ByWellKnownName", "Everyone"]);
        assert_eq!(until(&to_other, "Everyone"), ["Everyone"], "a signal for another peer reached this one");
    });
}

#[test]
fn a_signal_with_a_destination_reaches_it_without_a_rule() {
    on_bus("unicast-norule", |address| {
        // Asked for nothing: a broadcast doesn't reach it, a signal sent to
        // it does (the spec's use: no race with a later AddMatch).
        let addressed = Builder::address(address.as_str()).unwrap().name("org.olo.Test.Quiet").unwrap().build().unwrap();
        let to_addressed = members(&addressed, None);
        let sender = connect(&address);
        emit(&sender, None, "Everyone");
        emit(&sender, Some("org.olo.Test.Quiet"), "ForYou");
        assert_eq!(until(&to_addressed, "ForYou"), ["ForYou"]);
    });
}

#[test]
fn a_monitor_still_sees_directed_signals() {
    on_bus("unicast-monitor", |address| {
        let monitor = connect(&address);
        monitor.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus.Monitoring"), "BecomeMonitor", &(&[RULE][..], 0u32)).expect("BecomeMonitor");
        let seen = members(&monitor, None);
        let addressed = connect(&address);
        let sender = connect(&address);
        emit(&sender, Some(addressed.unique_name().unwrap().as_str()), "ToOne");
        emit(&sender, Some("org.olo.Test.Nobody"), "ToNobody");
        emit(&sender, None, "Everyone");
        assert_eq!(until(&seen, "Everyone"), ["ToOne", "ToNobody", "Everyone"]);
    });
}

/// The bus's own methods answer at `/` too, as dbus-daemon's and
/// dbus-broker's do: Flatpak's xdg-dbus-proxy asks for names' owners
/// there, and a sandboxed program waited for good on what it then hid.
#[test]
fn the_bus_answers_at_the_root_path() {
    on_bus("root-path", |address| {
        let owner = Builder::address(address.as_str()).unwrap().name("org.olo.Test.Owner").unwrap().build().unwrap();
        let asker = connect(&address);
        let call = |member: &str, arg: &str| asker.call_method(Some("org.freedesktop.DBus"), "/", Some("org.freedesktop.DBus"), member, &arg);
        let reply = call("GetNameOwner", "org.olo.Test.Owner").expect("GetNameOwner at /");
        assert_eq!(reply.body().deserialize::<String>().unwrap(), owner.unique_name().unwrap().as_str());
        call("AddMatch", RULE).expect("AddMatch at /");
        let seen = members(&asker, None);
        emit(&owner, None, "Everyone");
        assert_eq!(until(&seen, "Everyone"), ["Everyone"]);
    });
}

/// A bus that takes the test's connection and never answers it fails the
/// test within its deadline, the bus stopped, rather than holding it (and
/// its bus) for good: a broker can say "ready" and then stall in a
/// handshake (Astra's review of 2026-11-29: each test's first step was a
/// blocking handshake, before any bound).
#[test]
fn a_stalled_bus_fails_the_test_within_its_deadline() {
    let path = common::socket("stall");
    let address = format!("unix:path={path}");
    let started = Instant::now();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        within(Duration::from_millis(500), Stall::new(path.clone()), address, |address| {
            let _ = Builder::address(address.as_str()).unwrap().build();
        })
    }));
    assert!(failed.is_err(), "a bus that never answered passed");
    assert!(started.elapsed() < Duration::from_secs(5), "failed only after {:?}", started.elapsed());
    assert!(!std::path::Path::new(&path).exists(), "the stalled bus was left");
}
