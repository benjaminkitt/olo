//! An isolated desktop portal, two frontend connections and a display
//! peer that can hold a grant reply across a session change. The wake
//! locks' test (`inhibit.rs`) runs on the same private bus.
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

use crate::{Grants, portal};
use olo_protocol::{Reply, Request};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    process::{Command, Stdio},
    sync::mpsc,
};
use zbus::{
    blocking::{Connection, Proxy, connection::Builder},
    zvariant::{ObjectPath, OwnedValue},
};

#[path = "../../../tools/dev/test_dir.rs"]
#[allow(dead_code)]
mod test_dir;

const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

/// The most threads the child has for blocking work. The wake locks' test
/// keeps them all busy.
pub(crate) const WORKERS: usize = 4;

#[test]
#[ignore = "live: session teardown on a private olo-bus"]
fn closing_a_session_releases_only_its_own_grants() {
    on_a_private_bus(exercise);
}

/// Run the calling test's `exercise` in a child of its own, with a private
/// bus, home and runtime folder.
pub(crate) fn on_a_private_bus(exercise: fn()) {
    if std::env::var_os("OLO_PORTAL_CHILD").is_some() {
        std::thread::spawn(|| {
            std::thread::sleep(HANG_GUARD);
            eprintln!("hang guard waiting for the private portal");
            std::process::exit(2);
        });
        exercise();
        return;
    }
    // Room for the longest socket name in it, in the 107 bytes a socket's
    // path can have.
    let longest = olo_protocol::eis_socket(std::path::Path::new(""), "display");
    let folder = test_dir::with_limit("portal-", 107 - 1 - longest.as_os_str().len());
    let home = folder.path();
    let address = format!("unix:path={}/bus", home.display());
    let exe = std::env::current_exe().unwrap();
    let target = test_live::desktop_target();
    let mut child = Command::new(exe);
    child
        .env_clear()
        .env("OLO_PORTAL_CHILD", "1")
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("BLOCKING_MAX_THREADS", WORKERS.to_string())
        .env("OLO_SOCKET", home.join("display"))
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/absent", home.display()))
        .args(["--ignored", "--exact", std::thread::current().name().unwrap(), "--nocapture"]);
    let mut bus =
        Command::new(target.join("debug/olo-bus")).env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).args([&address, "--ready", "--with-parent"]).stdout(Stdio::piped()).spawn().unwrap();
    let stdout = bus.stdout.take().unwrap();
    let (ready, wait) = mpsc::channel();
    let reader = std::thread::Builder::new().spawn(move || {
        let _ = ready.send(BufReader::new(stdout).lines().next());
    });
    let result = match wait.recv_timeout(HANG_GUARD) {
        Ok(Some(Ok(line))) if line == "ready" => child.status(),
        _ => Err(std::io::Error::other("the private bus did not signal readiness")),
    };
    let _ = bus.kill();
    let stopped = bus.wait();
    let joined = reader.map(|thread| thread.join());
    folder.close().unwrap();
    stopped.unwrap();
    joined.unwrap().unwrap();
    assert!(result.unwrap().success());
}

const SESSION: &str = "org.freedesktop.impl.portal.Session";
const CAST: &str = "org.freedesktop.impl.portal.ScreenCast";
const REMOTE: &str = "org.freedesktop.impl.portal.RemoteDesktop";
const KEYS: &str = "org.freedesktop.impl.portal.GlobalShortcuts";
type Options = HashMap<String, OwnedValue>;

fn next_display(display: &UnixListener) -> (std::os::unix::net::UnixStream, Request) {
    loop {
        let (socket, _) = display.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&socket).read_line(&mut line).unwrap();
        let message = serde_json::from_str::<Request>(&line).unwrap();
        // Settings can reconnect to the display at any point.
        if matches!(message, Request::RemoteControl { .. } | Request::RemoteControlEnd { .. } | Request::GrabKeys { .. }) {
            break (socket, message);
        }
    }
}

#[test]
#[ignore = "live: backend lifetime on a private olo-bus"]
fn a_closed_bus_releases_the_backend_after_the_last_control_session() {
    use std::time::Duration;

    on_a_private_bus(|| {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
        let connect = || Builder::address(address.as_str()).unwrap().build().unwrap();
        let request = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/example/pick").unwrap();
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/session/example/share").unwrap();
        let display = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
        let ok = serde_json::to_string(&Reply::Ok).unwrap();
        for (active, granting) in [(false, false), (true, false), (true, true)] {
            let answer = |event| {
                if let portal::ToUi::Access(ask) = event {
                    ask.reply.try_send(Some(Vec::new())).unwrap();
                }
            };
            let server = portal::start(Some(&address), answer, Grants::default()).unwrap();
            let backend = server.connection.clone();
            let (left, released) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                server.wait();
                left.send(()).unwrap();
            });
            // Losing a client must leave the backend serving new calls.
            off_the_bus(connect());
            let remote = Proxy::new_owned(connect(), portal::NAME, portal::PATH, REMOTE).unwrap();
            let args = (&request, &path, "example", Options::new());
            assert_eq!(remote.call::<_, _, (u32, Options)>("CreateSession", &args).unwrap().0, 0);
            if active {
                assert_eq!(remote.call::<_, _, (u32, Options)>("SelectDevices", &args).unwrap().0, 0);
                assert_eq!(remote.call::<_, _, (u32, Options)>("Start", &(&request, &path, "example", "", Options::new())).unwrap().0, 0);
            }
            let grant = granting.then(|| {
                let args = (path.clone(), "example", Options::new());
                let remote = remote.clone();
                let call = std::thread::spawn(move || remote.call::<_, _, zbus::zvariant::OwnedFd>("ConnectToEIS", &args));
                let (socket, Request::RemoteControl { session, .. }) = next_display(&display) else { panic!("missing grant") };
                (call, socket, session)
            });
            assert!(matches!(released.try_recv(), Err(mpsc::TryRecvError::Empty)));
            off_the_bus(backend.clone());
            // CreateSession alone needs no Stop. Once started, control
            // without a screen must survive until app_server revokes it.
            if active {
                let still_running = || assert!(matches!(released.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout)));
                still_running();
                portal::end(&backend, path.as_str(), None);
                let expected = if let Some((call, mut socket, session)) = grant {
                    // Stop won the race with a libei grant. Its worker
                    // must still get a chance to revoke that grant.
                    still_running();
                    writeln!(socket, "{ok}").unwrap();
                    assert!(call.join().unwrap().is_err());
                    session
                } else {
                    path.to_string()
                };
                let (mut stop, Request::RemoteControlEnd { session }) = next_display(&display) else { panic!("missing revocation") };
                assert_eq!(session, expected);
                still_running();
                writeln!(stop, "{ok}").unwrap();
            }
            released.recv_timeout(Duration::from_secs(5)).expect("the disconnected backend stayed alive");
            worker.join().unwrap();
        }
    });
}

fn exercise() {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    let (send, events) = mpsc::channel();
    let backend = portal::serve(Some(&address), move |event| send.send(event).unwrap(), Default::default()).unwrap();
    let connect = || Builder::address(address.as_str()).unwrap().build().unwrap();
    let owner = connect();
    let other = connect();
    let request = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/example/pick").unwrap();
    let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/session/example/share").unwrap();
    let session = |who: &Connection, path: &ObjectPath<'_>| Proxy::new_owned(who.clone(), portal::NAME, path.to_owned(), SESSION).unwrap();
    let service = |who: &Connection, interface: &'static str| Proxy::new_owned(who.clone(), portal::NAME, portal::PATH, interface).unwrap();
    let create = |who: &Connection, interface| {
        let (code, _): (u32, Options) = service(who, interface).call("CreateSession", &(&request, &path, "example", Options::new())).unwrap();
        code
    };
    let close = |who: &Connection| session(who, &path).call::<_, _, ()>("Close", &());
    let select = || {
        let (code, _): (u32, Options) = service(&owner, REMOTE).call("SelectDevices", &(&request, &path, "example", Options::new())).unwrap();
        code
    };
    let monitor = |who: &Connection, path: &ObjectPath<'_>| {
        let reply: u32 = service(who, "org.freedesktop.impl.portal.Inhibit").call("CreateMonitor", &(&request, path, "example", "")).unwrap();
        assert_eq!(reply, 2);
    };
    // The desktop portal closes a refused monitor without an app Close.
    monitor(&owner, &path);
    close(&owner).expect("the frontend can finish a refused monitor");
    // A new frontend can start before Olo has heard that the last one is
    // gone, and it uses the same paths.
    monitor(&owner, &path);
    monitor(&other, &path);
    close(&other).expect("the next frontend can finish a refused monitor at the same path");
    assert!(matches!(close(&owner), Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject"));

    assert_eq!(create(&owner, REMOTE), 0);
    assert_eq!(create(&owner, CAST), 2);
    assert_eq!(create(&owner, KEYS), 2);
    monitor(&other, &path);
    assert!(matches!(close(&other), Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied"));
    assert_eq!(select(), 0);
    let (code, _): (u32, Options) = service(&owner, KEYS).call("ListShortcuts", &(&request, &path)).unwrap();
    assert_eq!(code, 2);
    // Deskbar and a stream loss can both race a Close in the frontend.
    let object = session(&owner, &path);
    let mut signals = object.receive_all_signals().unwrap();
    portal::end(&backend, path.as_str(), None);
    portal::end(&backend, path.as_str(), None);
    // A marker from the same connection bounds the observed signals.
    backend.emit_signal(None::<&str>, &path, SESSION, "Barrier", &()).unwrap();
    for expected in ["Closed", "Barrier"] {
        let signal = signals.next().unwrap();
        assert_eq!(signal.header().member().unwrap().as_str(), expected);
    }
    assert_eq!(select(), 2);
    assert!(matches!(close(&other), Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied"));
    close(&owner).expect("Close crossed the local stop");
    assert!(matches!(close(&owner), Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject"));
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));
    assert!(events.try_recv().is_err());

    // On Closed the frontend can immediately reuse the path without
    // sending Close. Only that owner can replace the outstanding reply.
    assert_eq!(create(&owner, CAST), 0);
    portal::end(&backend, path.as_str(), None);
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));
    assert_eq!(create(&other, REMOTE), 2);
    assert!(close(&other).is_err());
    assert_eq!(create(&owner, REMOTE), 0, "Closed permits immediate reuse without Close");
    assert_eq!(select(), 0);
    close(&owner).unwrap();
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));

    // The frontend goes away while the person is deciding.
    let leaving = connect();
    assert_eq!(create(&leaving, REMOTE), 0);
    let start = |who: &Connection| {
        let remote = service(who, REMOTE);
        let args = (request.clone(), path.clone(), "example", "", Options::new());
        let call = std::thread::spawn(move || remote.call::<_, _, (u32, Options)>("Start", &args));
        let portal::ToUi::Access(ask) = events.recv().unwrap() else { panic!("expected a permission question") };
        (call, ask)
    };
    let (call, ask) = start(&leaving);
    let names = zbus::blocking::fdo::DBusProxy::new(&owner).unwrap();
    let mut changes = names.receive_name_owner_changed().unwrap();
    let departed = leaving.unique_name().unwrap().to_string();
    leaving.close().unwrap();
    // Wait for the bus, without waiting for Olo to handle the signal.
    assert!(changes.any(|change| change.args().is_ok_and(|args| args.name().as_str() == departed && args.new_owner().is_none())));
    assert_eq!(create(&owner, REMOTE), 0);
    assert!(call.join().unwrap().is_err());
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Cancel(id) if id == request.as_str()));
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));
    assert!(ask.reply.send_blocking(Some(Vec::new())).is_err());
    assert_eq!(select(), 0);
    close(&owner).unwrap();
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));

    // An older portal can leave failed monitors unclaimed. Its oldest
    // reply goes first. A real session must outlive that eviction.
    assert_eq!(create(&owner, REMOTE), 0);
    let orphan = |i| ObjectPath::try_from(format!("{path}_{i}")).unwrap();
    for i in 0..=crate::session::MAX_REPLIES {
        monitor(&owner, &orphan(i));
    }
    assert!(session(&owner, &orphan(0)).call::<_, _, ()>("Close", &()).is_err());
    for i in 1..=crate::session::MAX_REPLIES {
        session(&owner, &orphan(i)).call::<_, _, ()>("Close", &()).unwrap();
    }
    assert_eq!(select(), 0);

    // Let app_server process the grant, but hold its reply across Stop
    // and a new session at the same path.
    let allow = || {
        let (call, ask) = start(&owner);
        ask.reply.send_blocking(Some(Vec::new())).unwrap();
        assert_eq!(call.join().unwrap().unwrap().0, 0);
    };
    let connect_eis = || {
        let remote = service(&owner, REMOTE);
        let args = (path.clone(), "example", Options::new());
        std::thread::spawn(move || remote.call::<_, _, zbus::zvariant::OwnedFd>("ConnectToEIS", &args))
    };
    allow();
    // A second --bus launch must leave Deskbar's Stop Remote Control
    // item in place when the running portal owns the name.
    let active = olo_protocol::SharingState::load();
    assert_eq!(active.shares[0].session, path.as_str());
    assert!(matches!(portal::serve(Some(&address), |_| {}, Default::default()), Err(zbus::Error::NameTaken)));
    assert_eq!(olo_protocol::SharingState::load(), active);
    let display = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
    let eis = UnixListener::bind(olo_protocol::eis_socket(&std::env::temp_dir(), &olo_xdg::display_name())).unwrap();
    let next = || next_display(&display);
    let grant = connect_eis();
    let (mut connection, Request::RemoteControl { session: id, .. }) = next() else { panic!("missing grant") };
    portal::end(&backend, path.as_str(), None);
    close(&owner).unwrap();
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));
    assert_eq!(create(&owner, REMOTE), 0);
    let ok = serde_json::to_string(&Reply::Ok).unwrap();
    writeln!(connection, "{ok}").unwrap();
    let (mut stop, Request::RemoteControlEnd { session: ended }) = next() else { panic!("missing revocation") };
    assert_eq!(ended, id);
    writeln!(stop, "{ok}").unwrap();
    assert!(grant.join().unwrap().is_err(), "a late reply handed out a revoked EIS socket");
    allow();
    let grant = connect_eis();
    let (mut connection, Request::RemoteControl { session: fresh, .. }) = next() else { panic!("missing new grant") };
    assert_ne!(fresh, id);
    writeln!(connection, "{ok}").unwrap();
    let _socket = grant.join().unwrap().unwrap();
    let _peer = eis.accept().unwrap();
    assert!(connect_eis().join().unwrap().is_err());
    close(&owner).unwrap();
    assert!(matches!(events.recv().unwrap(), portal::ToUi::Ended));
    let (mut stop, Request::RemoteControlEnd { session: ended }) = next() else { panic!("missing new revocation") };
    assert_eq!(ended, fresh);
    writeln!(stop, "{ok}").unwrap();

    // The frontend drops a live shortcut session. app_server sees EOF
    // on the socket that actually holds its keys.
    assert_eq!(create(&other, KEYS), 0);
    let keys = service(&other, KEYS);
    let wanted = vec![("talk", HashMap::from([("preferred_trigger", portal::value("CTRL+t"))]))];
    let args = (request.clone(), path.clone(), wanted, "", Options::new());
    let bind = std::thread::spawn(move || keys.call::<_, _, (u32, Options)>("BindShortcuts", &args));
    let grabbed = serde_json::to_string(&Reply::KeysGrabbed { refused: vec![] }).unwrap();
    let (mut probe, Request::GrabKeys { .. }) = next() else { panic!("missing key probe") };
    writeln!(probe, "{grabbed}").unwrap();
    let portal::ToUi::Shortcuts(ask) = events.recv().unwrap() else { panic!("expected a shortcuts question") };
    ask.reply.send_blocking(true).unwrap();
    let (mut held, Request::GrabKeys { keys }) = next() else { panic!("missing key grab") };
    assert_eq!(keys.len(), 1);
    writeln!(held, "{grabbed}").unwrap();
    assert_eq!(bind.join().unwrap().unwrap().0, 0);
    other.close().unwrap();
    assert_eq!(BufReader::new(held).read_line(&mut String::new()).unwrap(), 0);
    let (code, _): (u32, Options) = service(&owner, KEYS).call("ListShortcuts", &(&request, &path)).unwrap();
    assert_eq!(code, 2);
}

/// The session on the frontend, where the application can close it even
/// while the backend is away.
struct AppSession;

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl AppSession {
    fn close(&self) {}
}

#[test]
#[ignore = "live: shortcut sessions through a restart on a private olo-bus"]
fn portal_reload_keeps_shortcuts_for_live_sessions() {
    on_a_private_bus(restart_shortcuts);
}

fn restart_shortcuts() {
    use olo_protocol::Event;
    use std::{os::unix::net::UnixStream, time::Duration};

    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    let connect = || Builder::address(address.as_str()).unwrap().build().unwrap();
    let display = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
    let next = || loop {
        let mut socket = BufReader::new(display.accept().unwrap().0);
        let mut line = String::new();
        socket.read_line(&mut line).unwrap();
        if let Ok(Request::GrabKeys { keys }) = serde_json::from_str(&line) {
            break (socket.into_inner(), keys);
        }
    };
    let send = |socket: &mut UnixStream, reply| writeln!(socket, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
    let (tx, ui) = mpsc::channel();
    let serve = |grants| {
        let tx = tx.clone();
        portal::serve(Some(&address), move |event| tx.send(event).unwrap(), grants).unwrap()
    };
    let grants = Grants::default();
    let first = serve(grants.clone());
    let (owner, leaving, other) = (connect(), connect(), connect());
    let keys = |who: &Connection| Proxy::new_owned(who.clone(), portal::NAME, portal::PATH, KEYS).unwrap();
    let session = |who: &Connection, path: &ObjectPath<'_>| Proxy::new_owned(who.clone(), portal::NAME, path.to_owned(), SESSION).unwrap();
    let request = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/example/bind").unwrap();
    let path = |name: &str| ObjectPath::try_from(format!("{}/session/example/{name}", portal::PATH)).unwrap();
    let (talk, empty, closed, gone) = (path("talk"), path("empty"), path("closed"), path("gone"));
    let create = |who: &Connection, path: &ObjectPath<'_>| {
        let (code, _): (u32, Options) = keys(who).call("CreateSession", &(&request, path, "example", Options::new())).unwrap();
        assert_eq!(code, 0);
    };
    let list = |path: &ObjectPath<'_>| keys(&owner).call::<_, _, (u32, Options)>("ListShortcuts", &(&request, path)).unwrap();
    for (who, path) in [(&owner, &talk), (&owner, &empty), (&owner, &closed), (&leaving, &gone)] {
        who.object_server().at(path, AppSession).unwrap();
        create(who, path);
    }
    let wanted = [("talk", "CTRL+t"), ("mute", "CTRL+m"), ("busy", "CTRL+b")].map(|(id, trigger)| (id, HashMap::from([("preferred_trigger", portal::value(trigger))])));
    let args = (request.clone(), talk.clone(), wanted.to_vec(), "", Options::new());
    let service = keys(&owner);
    let bind = std::thread::spawn(move || service.call::<_, _, (u32, Options)>("BindShortcuts", &args).unwrap());
    let (mut probe, proposed) = next();
    let grant = || Reply::KeysGrabbed { refused: vec!["busy".into()] };
    send(&mut probe, grant());
    let portal::ToUi::Shortcuts(question) = ui.recv().unwrap() else { panic!("expected a shortcuts question") };
    question.reply.send_blocking(true).unwrap();
    let (mut before, requested) = next();
    assert_eq!(requested, proposed);
    send(&mut before, grant());
    let bound = bind.join().unwrap();
    assert_eq!(bound.0, 0);
    assert_eq!(list(&talk), bound);
    let unbound = list(&empty);

    // A Close reaches the first process after the snapshot. Wait for
    // removal there. It can't promise success to the caller.
    let left = grants.hand_over(Duration::MAX);
    assert_eq!(BufReader::new(before).read_line(&mut String::new()).unwrap(), 0);
    let old = session(&owner, &talk);
    let closing = std::thread::spawn(move || old.call::<_, _, ()>("Close", &()));
    while list(&talk).0 == 0 {
        std::thread::yield_now();
    }
    off_the_bus(first);
    let reply = closing.join().unwrap();
    off_the_bus(leaving);
    owner.object_server().remove::<AppSession, _>(&closed).unwrap();
    let _second = serve(Grants::taken_over(left));
    assert_eq!(list(&talk).0, 0, "the new backend lost the shortcut session");
    assert!(reply.is_err(), "Close reported success but the session lives on");
    assert_eq!(list(&talk), bound);
    assert_eq!(list(&empty), unbound);
    session(&owner, &empty).call::<_, _, ()>("Close", &()).unwrap();
    assert!(matches!(session(&other, &talk).call::<_, _, ()>("Close", &()), Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied"));

    // app_server goes before answering, then comes back.
    let (early, restored) = next();
    assert_eq!(restored, requested[..2], "the refused keys were requested again");
    drop(early);
    let (mut held, again) = next();
    assert_eq!(again, restored);
    let service = keys(&owner);
    let mut signals = service.receive_all_signals().unwrap();
    send(&mut held, Reply::KeysGrabbed { refused: vec!["mute".into()] });
    for (pressed, member) in [(true, "Activated"), (false, "Deactivated")] {
        send(&mut held, Reply::Event { event: Event::KeyGrab { id: "talk".into(), pressed } });
        let signal = signals.next().unwrap();
        assert_eq!(signal.header().member().unwrap().as_str(), member);
        let body = signal.body();
        let (path, id, _, _): (ObjectPath<'_>, String, u64, Options) = body.deserialize().unwrap();
        assert_eq!(path, talk);
        assert_eq!(id, "talk");
    }
    assert!(ui.try_recv().is_err(), "the portal asked again");
    for lost in [&closed, &gone] {
        assert_eq!(list(lost).0, 2);
    }

    // The new server refused Mute. Only Talk may be taken next time.
    drop(held);
    let (pending, retry) = next();
    assert_eq!(retry, requested[..1]);
    // Even an approved shortcut belongs to the frontend that asked.
    let wanted = vec![("next", HashMap::from([("preferred_trigger", portal::value("CTRL+n"))]))];
    let args = (request.clone(), talk.clone(), wanted, "", Options::new());
    assert_eq!(keys(&other).call::<_, _, (u32, Options)>("BindShortcuts", &args).unwrap().0, 2);

    // A rebind interrupts that handshake. Close interrupts the new
    // one too, and its reply can't reach a later use of the path.
    let service = keys(&owner);
    let bind = std::thread::spawn(move || service.call::<_, _, (u32, Options)>("BindShortcuts", &args).unwrap());
    assert_eq!(BufReader::new(pending).read_line(&mut String::new()).unwrap(), 0);
    let (mut probe, _) = next();
    send(&mut probe, Reply::KeysGrabbed { refused: vec![] });
    let portal::ToUi::Shortcuts(question) = ui.recv().unwrap() else { panic!("expected a new question") };
    question.reply.send_blocking(true).unwrap();
    let (pending, _) = next();
    session(&owner, &talk).call::<_, _, ()>("Close", &()).unwrap();
    create(&owner, &talk);
    assert_eq!(BufReader::new(pending).read_line(&mut String::new()).unwrap(), 0);
    assert_eq!(bind.join().unwrap().0, 2);
    assert_eq!(list(&talk), unbound);
    session(&owner, &talk).call::<_, _, ()>("Close", &()).unwrap();
    assert_eq!(list(&talk).0, 2);
}

/// Returns once the bus has seen `who` leave.
pub(crate) fn off_the_bus(who: Connection) {
    let watching = Builder::address(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap().as_str()).unwrap().build().unwrap();
    let names = zbus::blocking::fdo::DBusProxy::new(&watching).unwrap();
    let mut changes = names.receive_name_owner_changed().unwrap();
    let name = who.unique_name().unwrap().to_string();
    who.close().unwrap();
    assert!(changes.any(|change| change.args().is_ok_and(|args| args.name().as_str() == name && args.new_owner().is_none())));
}

#[test]
#[ignore = "live: shortcuts across a failed exec on a private olo-bus"]
fn portal_reload_resumes_after_a_failed_exec() {
    on_a_private_bus(|| {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
        let grants = Grants::default();
        let backend = portal::serve(Some(&address), |_| {}, grants.clone()).unwrap();
        let owner = Builder::address(address.as_str()).unwrap().build().unwrap();
        let keys = Proxy::new(&owner, portal::NAME, portal::PATH, KEYS).unwrap();
        let request = ObjectPath::try_from("/request").unwrap();
        let path = ObjectPath::try_from("/new").unwrap();
        let create = || keys.call::<_, _, (u32, Options)>("CreateSession", &(&request, &path, "example", Options::new())).unwrap().0;
        assert!(grants.hand_over(std::time::Duration::MAX).is_some());
        assert_eq!(create(), 2, "the next backend wouldn't know this session");
        grants.carry_on();
        assert_eq!(create(), 0);
        Proxy::new(&owner, portal::NAME, path.clone(), SESSION).unwrap().call::<_, _, ()>("Close", &()).unwrap();
        assert_eq!(create(), 0);

        // A bus restart can assign the same unique name to a new client.
        owner.object_server().at(&path, AppSession).unwrap();
        let mut left: serde_json::Value = serde_json::from_str(&grants.hand_over(std::time::Duration::MAX).unwrap()).unwrap();
        left["shortcuts"]["bus"] = "another bus".into();
        off_the_bus(backend);
        let _next = portal::serve(Some(&address), |_| {}, Grants::taken_over(Some(left.to_string()))).unwrap();
        assert_eq!(create(), 0, "a session from a different bus kept this path");
    });
}

mod shortcuts {
    use super::*;
    use olo_protocol::{Client, Event};
    use std::{io::Read, os::unix::net::UnixStream, thread, time::Duration};
    use zbus::blocking::MessageIterator;

    const PATH: &str = "/org/freedesktop/portal/desktop/session/test/keys";
    const FIRST: &str = "/request/first";
    const SECOND: &str = "/request/second";

    fn connect() -> Connection {
        Builder::address(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap().as_str()).unwrap().build().unwrap()
    }

    fn keys(who: &Connection) -> Proxy<'static> {
        Proxy::new_owned(who.clone(), portal::NAME, portal::PATH, KEYS).unwrap()
    }

    fn path(p: &'static str) -> ObjectPath<'static> {
        ObjectPath::try_from(p).unwrap()
    }

    fn list(who: &Connection) -> (u32, Options) {
        keys(who).call("ListShortcuts", &(path(FIRST), path(PATH))).unwrap()
    }

    fn bind(who: &Connection, request: &'static str, id: &'static str) -> thread::JoinHandle<(u32, Options)> {
        let keys = keys(who);
        let wanted = vec![(id, HashMap::from([("preferred_trigger", portal::value("CTRL+t"))]))];
        thread::spawn(move || keys.call("BindShortcuts", &(path(request), path(PATH), wanted, "", Options::new())).unwrap())
    }

    fn next(display: &UnixListener) -> (UnixStream, Vec<(String, String)>) {
        loop {
            let mut socket = BufReader::new(display.accept().unwrap().0);
            let mut line = String::new();
            socket.read_line(&mut line).unwrap();
            if let Ok(Request::GrabKeys { keys }) = serde_json::from_str(&line) {
                return (socket.into_inner(), keys);
            }
        }
    }

    fn send(mut socket: &UnixStream, reply: Reply) {
        writeln!(socket, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
    }

    fn grant(display: &UnixListener) -> UnixStream {
        let (stream, _) = next(display);
        send(&stream, Reply::KeysGrabbed { refused: Vec::new() });
        stream
    }

    fn allowed() -> std::path::PathBuf {
        std::env::temp_dir().join(".config/olo/global-shortcuts.json")
    }

    struct Fixture {
        backend: Connection,
        owner: Connection,
        display: UnixListener,
        grants: Grants,
        ui: mpsc::Receiver<portal::ToUi>,
    }

    impl Fixture {
        fn new() -> Self {
            Self::serve(None)
        }

        fn serve(address: Option<&str>) -> Self {
            let display = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
            let (tx, ui) = mpsc::channel();
            let grants = Grants::default();
            let backend = portal::serve(address, move |event| tx.send(event).unwrap(), grants.clone()).unwrap();
            let owner = connect();
            let (code, _): (u32, Options) = keys(&owner).call("CreateSession", &(path(FIRST), path(PATH), "example", Options::new())).unwrap();
            assert_eq!(code, 0);
            Self { backend, owner, display, grants, ui }
        }

        fn close(&self) {
            Proxy::new(&self.owner, portal::NAME, PATH, SESSION).unwrap().call::<_, _, ()>("Close", &()).unwrap();
        }

        fn approve(&self) -> UnixStream {
            let call = bind(&self.owner, FIRST, "talk");
            grant(&self.display);
            let portal::ToUi::Shortcuts(ask) = self.ui.recv().unwrap() else { panic!("missing question") };
            ask.reply.send_blocking(true).unwrap();
            let held = grant(&self.display);
            assert_eq!(call.join().unwrap().0, 0);
            held
        }
    }

    #[test]
    #[ignore = "live: shortcut ownership on a private olo-bus"]
    fn shortcuts_fix1_only_the_owner_can_list() {
        on_a_private_bus(|| {
            let f = Fixture::new();
            let _held = f.approve();
            assert_eq!(list(&connect()), (2, Options::new()));
            assert_eq!(list(&f.owner).0, 0);
        });
    }

    #[test]
    #[ignore = "live: a pending availability probe on a private olo-bus"]
    fn shortcuts_fix1_close_interrupts_the_probe() {
        on_a_private_bus(|| {
            let f = Fixture::new();
            let call = bind(&f.owner, FIRST, "talk");
            let (mut probe, _) = next(&f.display);
            f.close();
            probe.set_nonblocking(true).unwrap();
            assert_eq!(probe.read(&mut [0]).expect("the probe stayed open after Close"), 0);
            assert_eq!(call.join().unwrap().0, 2);
            assert!(f.ui.try_recv().is_err());
        });
    }

    #[test]
    #[ignore = "live: overlapping shortcut questions on a private olo-bus"]
    fn shortcuts_fix1_superseded_approval_is_discarded() {
        on_a_private_bus(|| {
            let f = Fixture::new();
            let a = bind(&f.owner, FIRST, "old");
            grant(&f.display);
            let portal::ToUi::Shortcuts(first) = f.ui.recv().unwrap() else { panic!("missing first question") };
            let b = bind(&f.owner, SECOND, "new");
            grant(&f.display);
            let mut cancelled = false;
            let second = loop {
                match f.ui.recv().unwrap() {
                    portal::ToUi::Cancel(id) if id == FIRST => cancelled = true,
                    portal::ToUi::Shortcuts(ask) => break ask,
                    _ => panic!("unexpected message"),
                }
            };
            second.reply.send_blocking(true).unwrap();
            let _held = grant(&f.display);
            let bound = b.join().unwrap();
            assert_eq!(bound.0, 0);
            let late = first.reply.send_blocking(true);
            assert_eq!(a.join().unwrap().0, 2);
            assert_eq!(list(&f.owner), bound);
            olo_kit::store::flush();
            let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(allowed()).unwrap()).unwrap();
            assert_eq!(saved["example"][0]["id"], "new", "the old dialog changed the remembered shortcut");
            assert!(cancelled && late.is_err(), "the old question stayed open");
        });
    }

    #[test]
    #[ignore = "live: a lost shortcut session on a private olo-bus"]
    fn shortcuts_fix1_missing_session_blocks_a_bind() {
        on_a_private_bus(|| validation(false));
    }

    #[test]
    #[ignore = "live: an unanswered session check on a private olo-bus"]
    fn shortcuts_fix1_unanswered_check_blocks_a_bind() {
        on_a_private_bus(|| validation(true));
    }

    fn validation(timeout: bool) {
        let Fixture { backend, owner, display, grants, .. } = Fixture::new();
        olo_kit::store::write(&allowed(), br#"{"example":[{"id":"talk","description":"","keys":"Ctrl+T"}]}"#).unwrap();
        let state = grants.hand_over(Duration::MAX);
        off_the_bus(backend);
        // Handle Introspect ourselves so the frontend is alive but its
        // session hasn't been confirmed when both methods arrive.
        let mut frontend = MessageIterator::from(&owner);
        let next_backend = portal::serve(None, |_| {}, Grants::taken_over(state)).unwrap();
        let check = frontend.find(|m| m.as_ref().unwrap().header().member().is_some_and(|n| n == "Introspect")).unwrap().unwrap();
        assert_eq!(check.header().path().unwrap().as_str(), PATH);
        let server = thread::spawn(move || {
            let mut grabbed = Vec::new();
            loop {
                let (s, keys) = next(&display);
                send(&s, Reply::KeysGrabbed { refused: vec![] });
                if keys.is_empty() {
                    return grabbed.len();
                }
                grabbed.push(s);
            }
        });
        let mut calls = MessageIterator::from(&next_backend);
        let bind = bind(&owner, FIRST, "talk");
        let other = owner.clone();
        let list = thread::spawn(move || list(&other));
        let mut waiting = vec!["BindShortcuts", "ListShortcuts"];
        while !waiting.is_empty() {
            let call = calls.next().unwrap().unwrap();
            if let Some(member) = call.header().member() {
                waiting.retain(|&name| name != member.as_str());
            }
        }
        drop(calls);
        if !timeout {
            owner.reply(&check.header(), &"<node/>").unwrap();
        }
        let bound = bind.join().unwrap().0;
        let listed = list.join().unwrap().0;
        // An empty grab bounds everything the display was asked for.
        Client::connect().unwrap().request(&Request::GrabKeys { keys: Vec::new() }).unwrap();
        assert_eq!((bound, listed, server.join().unwrap()), (2, 2, 0));
    }

    #[test]
    #[ignore = "live: a missing release after app_server restarts"]
    fn shortcuts_fix1_release_on_stream_loss() {
        on_a_private_bus(|| held_key(false));
    }

    #[test]
    #[ignore = "live: a missing release when the portal restarts"]
    fn shortcuts_fix1_release_on_handover() {
        on_a_private_bus(|| held_key(true));
    }

    fn held_key(restart: bool) {
        let f = Fixture::new();
        f.owner.object_server().at(PATH, AppSession).unwrap();
        let service = keys(&f.owner);
        let mut signals = service.receive_all_signals().unwrap();
        let held = f.approve();
        send(&held, Reply::Event { event: Event::KeyGrab { id: "talk".into(), pressed: true } });
        let edge = |m: zbus::Message, member| {
            assert_eq!(m.header().member().unwrap().as_str(), member);
            let body = m.body();
            let (session, id, _, _): (ObjectPath<'_>, String, u64, Options) = body.deserialize().unwrap();
            assert_eq!(session, path(PATH));
            assert_eq!(id, "talk");
        };
        edge(signals.next().unwrap(), "Activated");
        let state = if restart {
            f.grants.hand_over(Duration::MAX)
        } else {
            drop(held);
            let (again, _) = next(&f.display);
            send(&again, Reply::KeysGrabbed { refused: vec!["talk".into()] });
            None
        };
        f.backend.emit_signal(None::<&str>, portal::PATH, KEYS, "Barrier", &()).unwrap();
        edge(signals.next().unwrap(), "Deactivated");
        assert_eq!(signals.next().unwrap().header().member().unwrap().as_str(), "Barrier");
        if restart {
            off_the_bus(f.backend);
            let _new = portal::serve(None, |_| {}, Grants::taken_over(state)).unwrap();
            let (again, _) = next(&f.display);
            send(&again, Reply::KeysGrabbed { refused: vec!["talk".into()] });
            assert_eq!(list(&f.owner).0, 0);
        }
    }

    #[test]
    #[ignore = "live: outstanding keys on a private olo-bus"]
    fn each_binding_releases_its_keys_before_the_next_one() {
        on_a_private_bus(|| {
            let f = Fixture::new();
            let service = keys(&f.owner);
            let mut signals = service.receive_all_signals().unwrap();
            let mut expect = |member: &str| assert_eq!(signals.next().unwrap().header().member().unwrap().as_str(), member);
            let press = |held: &UnixStream| send(held, Reply::Event { event: Event::KeyGrab { id: "talk".into(), pressed: true } });
            let first = f.approve();
            press(&first);
            expect("Activated");
            let rebind = bind(&f.owner, SECOND, "talk");
            let second = grant(&f.display);
            assert_eq!(rebind.join().unwrap().0, 0);
            press(&second);
            expect("Deactivated");
            expect("Activated");

            assert!(f.grants.hand_over(Duration::MAX).is_some());
            f.grants.carry_on();
            let third = grant(&f.display);
            press(&third);
            expect("Deactivated");
            expect("Activated");

            f.close();
            let (code, _): (u32, Options) = service.call("CreateSession", &(path(FIRST), path(PATH), "example", Options::new())).unwrap();
            assert_eq!(code, 0);
            f.backend.emit_signal(None::<&str>, portal::PATH, KEYS, "Barrier", &()).unwrap();
            expect("Deactivated");
            expect("Barrier");
        });
    }

    #[test]
    #[ignore = "live: a stalled connection to a private olo-bus"]
    fn shortcuts_fix2_a_stalled_release_cannot_hold_up_an_upgrade() {
        on_a_private_bus(|| {
            let line = crate::inhibit::tests::Line::new();
            let f = Fixture::serve(Some(&line.address));
            let service = keys(&f.owner);
            let mut signals = service.receive_all_signals().unwrap();
            let mut expect = |member: &str| assert_eq!(signals.next().unwrap().header().member().unwrap().as_str(), member);
            let press = |held: &UnixStream| send(held, Reply::Event { event: Event::KeyGrab { id: "talk".into(), pressed: true } });
            let held = f.approve();
            press(&held);
            expect("Activated");
            line.stop(&f.backend);

            // The bus can't take Deactivated until this thread lets it.
            let grants = f.grants.clone();
            let (tx, rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let start = std::time::Instant::now();
                let state = grants.hand_over(crate::inhibit::COOKIES_OUT);
                tx.send((state, start.elapsed())).unwrap();
            });
            let Ok((state, elapsed)) = rx.recv_timeout(HANG_GUARD / 5) else {
                line.go_on.send(()).unwrap();
                worker.join().unwrap();
                panic!("handover waited for the stalled bus");
            };
            worker.join().unwrap();
            assert!(state.is_some());
            eprintln!("handover returned after {elapsed:?} with the bus still stopped");
            f.grants.carry_on();

            // A second upgrade must still see the first release in flight.
            let (table, pending) = f.grants.shortcuts.hand_over();
            drop(table);
            let done = pending.expect("lost track of the stalled release");
            assert!(!done.is_closed());
            f.grants.shortcuts.carry_on();
            line.go_on.send(()).unwrap();
            assert!(done.recv_blocking().is_err());

            let again = grant(&f.display);
            press(&again);
            expect("Deactivated");
            expect("Activated");
            f.close();
            expect("Deactivated");
            f.backend.emit_signal(None::<&str>, portal::PATH, KEYS, "Barrier", &()).unwrap();
            expect("Barrier");
        });
    }

    #[test]
    #[ignore = "live: a shortcut approval across a failed exec on a private olo-bus"]
    fn shortcuts_fix2_a_cancelled_bind_cannot_save_after_a_failed_upgrade() {
        on_a_private_bus(|| {
            use std::{ffi::CString, fs, os::unix::fs::FileTypeExt as _};
            let f = Fixture::new();
            let call = bind(&f.owner, FIRST, "talk");
            grant(&f.display);
            let portal::ToUi::Shortcuts(ask) = f.ui.recv().unwrap() else { panic!("missing question") };

            // Hold the worker in the read of the current permissions.
            let file = allowed();
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let name = CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: name is a terminated path in this test's private home.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            ask.reply.send_blocking(true).unwrap();
            let writing = fs::File::options().write(true).open(&file).unwrap();
            assert!(f.grants.hand_over(Duration::MAX).is_some());
            f.grants.carry_on();
            drop(writing);

            assert_eq!(call.join().unwrap().0, 2);
            assert!(fs::metadata(file).unwrap().file_type().is_fifo(), "the cancelled binding replaced the permissions file");
        });
    }
}
