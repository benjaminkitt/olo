//! Following NetworkManager while it is on the bus but can't be followed
//! yet (`olo_system::network::follow_links`), on a private bus of the
//! test's own: a stand-in holds NetworkManager's name and won't say what
//! its devices are, as NetworkManager does for a moment as it starts.
//! Remote Desktop's service follows Wi-Fi networks this way.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::BufRead as _,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use olo_system::network::{self, FOLLOW_TRIES};

/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(75);
const NM: &str = "org.freedesktop.NetworkManager";

/// NetworkManager as it is while it starts: its name taken, its devices
/// not known yet.
struct Starting;

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Starting {
    #[zbus(property)]
    fn devices(&self) -> zbus::fdo::Result<Vec<zbus::zvariant::OwnedObjectPath>> {
        Err(zbus::fdo::Error::Failed("not started yet".into()))
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A stand-in for NetworkManager on `bus`, taking the name from the one
/// there before it (as NetworkManager started again would).
fn starting(bus: &str) -> zbus::blocking::Connection {
    let b = zbus::blocking::connection::Builder::address(bus).unwrap().serve_at("/org/freedesktop/NetworkManager", Starting).unwrap();
    b.name(NM).unwrap().allow_name_replacements(true).replace_existing_names(true).build().unwrap()
}

/// Asked again a few times, less often each time, then not until
/// NetworkManager starts again, and the same after that: never asked
/// over and over while it holds its name. Gives up once the bus goes.
#[ignore = "live: a private bus daemon"]
#[test]
fn networkmanager_that_cant_be_followed_is_asked_again_a_few_times_then_once_it_starts_again() {
    let folder = test_dir::new("bus-");
    let dir = folder.path();
    std::fs::write(
        dir.join("bus.conf"),
        format!(
            "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n<busconfig><type>session</type><listen>unix:path={}/bus</listen><policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>\n",
            dir.display()
        ),
    )
    .unwrap();
    // (It prints its address once it listens.)
    let daemon =
        match Command::new("dbus-daemon").arg(format!("--config-file={}", dir.join("bus.conf").display())).args(["--nofork", "--print-address=1"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
        {
            Ok(d) => d,
            Err(e) => {
                eprintln!("skipped: no dbus-daemon to run a private bus on ({e}; TODO #41)");
                return;
            }
        };
    let mut daemon = Daemon(daemon);
    let out = daemon.0.stdout.take().unwrap();
    let (address_tx, address) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(out).read_line(&mut line);
        let _ = address_tx.send(line.trim().to_owned());
    });
    let bus = address.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the bus");
    // SAFETY: set before any thread of this test reads the environment
    // (the only test in this program).
    unsafe { std::env::set_var("OLO_NM_BUS", &bus) };

    // What asks the bus to be told when NetworkManager starts again.
    let monitor = zbus::blocking::connection::Builder::address(bus.as_str()).unwrap().build().unwrap();
    let watched = zbus::blocking::MessageIterator::from(&monitor);
    monitor
        .call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus.Monitoring"), "BecomeMonitor", &(&["type='method_call',member='AddMatch'"] as &[&str], 0u32))
        .unwrap();
    let (waits_tx, waits) = mpsc::channel();
    std::thread::spawn(move || {
        for m in watched.flatten() {
            let rule = m.body().deserialize::<String>().unwrap_or_default();
            if rule.contains("member='NameOwnerChanged'") && rule.contains(&format!("arg0='{NM}'")) && waits_tx.send(()).is_err() {
                return;
            }
        }
    });

    let first = starting(&bus);
    let (pauses, failures) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(0u32)));
    let (paused, failed) = (Arc::clone(&pauses), Arc::clone(&failures));
    let (ended_tx, ended) = mpsc::channel();
    std::thread::spawn(move || {
        let r = network::follow_links(|_| panic!("followed a NetworkManager that can't be"), |d| paused.lock().unwrap().push(d.as_secs()), |_| *failed.lock().unwrap() += 1);
        let _ = ended_tx.send(r);
    });
    let tries = FOLLOW_TRIES + 1;
    let backoff: Vec<u64> = (0..FOLLOW_TRIES).map(|i| 1 << i).collect();

    // Asked FOLLOW_TRIES + 1 times, then waiting for NetworkManager to
    // start again.
    waits.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for it to wait for NetworkManager");
    assert_eq!(*failures.lock().unwrap(), tries);
    assert_eq!(*pauses.lock().unwrap(), backoff);

    // Started again: as many again, then waiting again.
    let again = starting(&bus);
    drop(first);
    waits.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for it to wait for NetworkManager again");
    assert_eq!(*failures.lock().unwrap(), 2 * tries, "asked more or fewer times after NetworkManager started again");
    assert_eq!(*pauses.lock().unwrap(), [backoff.clone(), backoff].concat());

    // The bus gone: it gives up, asking nothing more.
    drop(daemon);
    let r = ended.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for it to give up");
    assert!(r.is_err(), "followed with no bus");
    assert_eq!(*failures.lock().unwrap(), 2 * tries);
    drop(again);
}
