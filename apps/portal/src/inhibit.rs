//! Keeping the screens awake for apps: during a call, a video, a
//! presentation. Two ways in, both here: the Inhibit portal
//! (`org.freedesktop.impl.portal.Inhibit`: an inhibition lasts until the
//! portal closes its request object), and `org.freedesktop.ScreenSaver`
//! (what Chromium's and Electron's wake locks, and older apps, call: a
//! cookie, until UnInhibit or the caller leaves the bus). Each one holds
//! a connection to app_server open with `KeepAwake`, which keeps the
//! screens from dimming, sleeping or locking until it closes; app_server
//! counts them with the app inhibitors (Deskbar's cup shows them).

use olo_sync::Mutex;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use zbus::{
    Connection,
    message::Header,
    names::{OwnedUniqueName, UniqueName},
    zvariant::{OwnedObjectPath, OwnedValue},
};

use crate::session::Registry;

/// Inhibition flags (bits): logging out, switching user, suspending, idle.
const SUSPEND: u32 = 4;
const IDLE: u32 = 8;

/// How long a call may take to get its hold: the owner check, the wait
/// for a worker and app_server's answer together. A D-Bus caller gives up
/// after 25 s. A hold granted later would have a cookie that nobody was
/// given.
const ANSWER: Duration = Duration::from_secs(10);

/// A connection to app_server keeping the screens awake while it lives.
struct Awake(#[allow(dead_code)] olo_protocol::Client);

impl Awake {
    fn keep(why: String, deadline: Instant) -> Option<Awake> {
        let ask = || {
            let mut c = olo_protocol::Client::connect_until(deadline)?;
            c.request(&olo_protocol::Request::KeepAwake { why, sleep_only: false })?;
            c.clear_deadline()?;
            Ok::<_, olo_protocol::ClientError>(Awake(c))
        };
        ask().map_err(|e| tracing::warn!("portal: app_server won't keep awake: {e}")).ok()
    }
}

/// The holds asked for through one of the two ways in, by cookie. A hold
/// is here before app_server is asked for it, so that a caller who lets
/// go or leaves meanwhile ends it.
#[derive(Default, Clone)]
pub struct Holds(Arc<Mutex<Table>>);

#[derive(Default)]
struct Table {
    last: u32,
    holds: HashMap<u32, Hold>,
}

struct Hold {
    /// Who asked. The hold ends when this connection leaves the bus.
    owner: OwnedUniqueName,
    /// Where its [`Held`] is, for the portal's.
    request: Option<OwnedObjectPath>,
    /// None until app_server answers, and if it refuses.
    awake: Option<Awake>,
}

impl Holds {
    /// A cookie that no hold has, for [`begin`](Self::begin).
    fn cookie(&self) -> u32 {
        let mut table = self.0.lock().unwrap();
        loop {
            table.last = table.last.wrapping_add(1).max(1);
            if !table.holds.contains_key(&table.last) {
                return table.last;
            }
        }
    }

    /// Record a hold. Its `request` is exported already: `end` removes
    /// both, and can come as soon as the hold is here.
    fn begin(&self, cookie: u32, owner: &UniqueName<'_>, request: Option<OwnedObjectPath>) {
        self.0.lock().unwrap().holds.insert(cookie, Hold { owner: owner.to_owned().into(), request, awake: None });
    }

    /// Ask app_server for the hold. False when it has ended meanwhile,
    /// `deadline` has passed or app_server doesn't take it.
    async fn keep(&self, conn: &Connection, cookie: u32, deadline: Instant, why: impl FnOnce() -> String + Send + 'static) -> bool {
        let Some(owner) = self.0.lock().unwrap().holds.get(&cookie).map(|hold| hold.owner.clone()) else { return false };
        // The owner might have left before `begin`. If it leaves after
        // this check, `left` finds the hold.
        match Registry::connected(conn, &owner).await {
            Ok(true) => {}
            result => {
                if let Err(e) = result {
                    tracing::warn!("portal: couldn't check who asked to keep awake: {e}");
                }
                self.end(conn, cookie).await;
                return false;
            }
        }
        let holds = self.clone();
        let ask = move || {
            let why = why();
            // Workers can be busy for as long as a person takes to pick a
            // colour. Asking lights a sleeping display, so app_server
            // isn't asked for a hold that has ended or comes too late.
            let wanted = Instant::now() < deadline && holds.0.lock().unwrap().holds.contains_key(&cookie);
            if wanted { Awake::keep(why, deadline) } else { None }
        };
        let awake = blocking::unblock(ask).await;
        let mut table = self.0.lock().unwrap();
        // If the hold has ended or this is too late, its connection closes
        // here.
        let Some(hold) = table.holds.get_mut(&cookie).filter(|_| Instant::now() < deadline) else { return false };
        hold.awake = awake;
        hold.awake.is_some()
    }

    async fn end(&self, conn: &Connection, cookie: u32) {
        let Some(hold) = self.0.lock().unwrap().holds.remove(&cookie) else { return };
        if let Some(path) = &hold.request
            && let Err(e) = conn.object_server().remove::<Held, _>(path.as_ref()).await
        {
            tracing::warn!("portal: couldn't remove the request {path}: {e}");
        }
    }

    /// The connection `owner` left the bus, and its holds end.
    async fn left(&self, conn: &Connection, owner: &str) {
        let cookies: Vec<u32> = self.0.lock().unwrap().holds.iter().filter(|(_, hold)| hold.owner.as_str() == owner).map(|(cookie, _)| *cookie).collect();
        for cookie in cookies {
            self.end(conn, cookie).await;
        }
    }
}

/// What app_server is told: the program and its reason, those there are.
fn why(app: String, reason: String) -> String {
    [app, reason].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(": ")
}

/// `org.freedesktop.impl.portal.Inhibit`.
pub struct Inhibit {
    pub registry: Registry,
    pub holds: Holds,
}

// A Close can come right behind its Inhibit, and zbus looks for the
// request's object as soon as it takes up the Close. With `spawn = false`
// it finishes each call here before it takes up the next. So nothing here
// may wait for app_server, for files or for a reply from the bus. The
// portal's other calls would wait too, and with 64 of them queued zbus
// no longer reads the reply.
#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit", spawn = false)]
impl Inhibit {
    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        _window: String,
        flags: u32,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) {
        let deadline = Instant::now() + ANSWER;
        if flags & (SUSPEND | IDLE) == 0 {
            return;
        }
        let Some(owner) = header.sender() else { return };
        let reason = options.get("reason").and_then(|v| String::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
        let cookie = self.holds.cookie();
        match conn.object_server().at(handle.as_ref(), Held { holds: self.holds.clone(), cookie }).await {
            Ok(true) => {}
            result => {
                tracing::warn!("portal: couldn't export the request {handle}: {result:?}");
                return;
            }
        }
        // Kept until the portal closes the request (the app let go, or
        // left), or leaves the bus itself.
        self.holds.begin(cookie, owner, Some(handle));
        let (holds, bus) = (self.holds.clone(), conn.clone());
        let keep = async move { holds.keep(&bus, cookie, deadline, move || why(crate::app_name(&app_id), reason)).await };
        conn.executor().spawn(keep, "portal-inhibit").detach();
    }

    /// Session state isn't reported (logging out isn't held up).
    async fn create_monitor(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _window: String,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> u32 {
        // The frontend calls Session.Close even on failure. A monitor
        // grants nothing and never holds a wake lock.
        self.registry.refuse(conn, header, &session_handle).await;
        2
    }

    fn query_end_response(&self, _session_handle: OwnedObjectPath) {}

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }
}

/// The request an inhibition lives in. It stays if app_server refuses the
/// hold, since the frontend passes an error from Close on to the app.
struct Held {
    holds: Holds,
    cookie: u32,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Held {
    async fn close(&self, #[zbus(connection)] conn: &Connection) {
        self.holds.end(conn, self.cookie).await;
    }
}

/// `org.freedesktop.ScreenSaver`'s inhibitions.
#[derive(Default, Clone)]
pub struct ScreenSaver(pub Holds);

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    async fn inhibit(&self, application_name: String, reason_for_inhibit: String, #[zbus(connection)] conn: &Connection, #[zbus(header)] header: Header<'_>) -> u32 {
        let deadline = Instant::now() + ANSWER;
        let Some(owner) = header.sender() else { return 0 };
        let cookie = self.0.cookie();
        self.0.begin(cookie, owner, None);
        let kept = self.0.keep(conn, cookie, deadline, move || why(application_name, reason_for_inhibit));
        // The caller is answered in time even if every worker is busy.
        let late = async {
            async_io::Timer::at(deadline).await;
            tracing::warn!("portal: a wake lock wasn't granted in time");
            false
        };
        if !futures_lite::future::or(kept, late).await {
            self.0.end(conn, cookie).await;
            return 0;
        }
        cookie
    }

    async fn un_inhibit(&self, cookie: u32, #[zbus(connection)] conn: &Connection) {
        self.0.end(conn, cookie).await;
    }

    fn get_active(&self) -> bool {
        false
    }

    fn get_active_time(&self) -> u32 {
        0
    }

    fn simulate_user_activity(&self) {}
}

/// Serve `org.freedesktop.ScreenSaver` on `conn` (both paths apps use),
/// if no one else has the name.
pub fn serve_screensaver(conn: &zbus::blocking::Connection, saver: ScreenSaver) -> zbus::Result<()> {
    for path in ["/org/freedesktop/ScreenSaver", "/ScreenSaver"] {
        conn.object_server().at(path, saver.clone())?;
    }
    let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
    match conn.request_name_with_flags("org.freedesktop.ScreenSaver", flags)? {
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner => {}
        _ => return Err(zbus::Error::NameTaken),
    }
    Ok(())
}

/// End the holds and sessions of a connection that leaves the bus. Watch
/// before taking a name on it, even if another service already owns
/// ScreenSaver.
pub fn watch_owners(conn: &zbus::blocking::Connection, holds: [Holds; 2], registry: Registry) -> zbus::Result<()> {
    let bus = conn.inner().clone();
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn)?;
    let changes = dbus.receive_name_owner_changed()?;
    std::thread::Builder::new()
        .name("portal-owners".into())
        .spawn(move || {
            for change in changes {
                if let Ok(args) = change.args()
                    && args.new_owner().is_none()
                    && args.name().starts_with(':')
                {
                    for holds in &holds {
                        zbus::block_on(holds.left(&bus, args.name()));
                    }
                    registry.left(&bus, args.name());
                }
            }
        })
        .map_err(|e| zbus::Error::Failure(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{portal, session_tests::on_a_private_bus};
    use std::{
        io::{BufRead as _, BufReader, ErrorKind, Write as _},
        os::unix::net::{UnixListener, UnixStream},
        sync::atomic::{AtomicBool, Ordering},
    };
    use zbus::{
        Message,
        blocking::{Connection, MessageIterator, Proxy, connection::Builder},
        message::Type,
        zvariant::DynamicType,
    };

    const INHIBIT: &str = "org.freedesktop.impl.portal.Inhibit";
    const REQUEST: &str = "org.freedesktop.impl.portal.Request";
    const SAVER: &str = "org.freedesktop.ScreenSaver";

    #[test]
    #[ignore = "live: wake locks on a private olo-bus"]
    fn a_wake_lock_ends_with_its_request_and_its_caller() {
        on_a_private_bus(exercise);
    }

    /// app_server's end of a connection that asked to keep awake.
    struct Asked(BufReader<UnixStream>);

    impl Asked {
        /// (On a slow machine the portal may have given up already.)
        fn grant(&mut self) {
            let _ = writeln!(self.0.get_mut(), "{}", serde_json::to_string(&olo_protocol::Reply::Ok).unwrap());
        }

        fn held(&mut self) -> bool {
            self.0.get_ref().set_nonblocking(true).unwrap();
            let open = matches!(self.0.read_line(&mut String::new()), Err(e) if e.kind() == ErrorKind::WouldBlock);
            self.0.get_ref().set_nonblocking(false).unwrap();
            open
        }

        /// Waits for the portal to let go. Only the harness's hang guard
        /// ends the wait for one that never does.
        fn released(mut self) {
            let end = self.0.read_line(&mut String::new());
            assert!(matches!(&end, Ok(0)) || matches!(&end, Err(e) if e.kind() == ErrorKind::ConnectionReset), "{end:?}");
        }
    }

    fn exercise() {
        let display = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
        let backend = portal::serve(Some(&address), |_| {}).unwrap();
        let connect = || Builder::address(address.as_str()).unwrap().build().unwrap();
        // The next KeepAwake (settings and notifications are turned away).
        let next = || loop {
            let (socket, _) = display.accept().unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).unwrap();
            if let olo_protocol::Request::KeepAwake { why, .. } = serde_json::from_str(&line).unwrap() {
                break (why, Asked(socket));
            }
        };
        // The next for `reason`. Earlier cases' late ones are turned away.
        let asked = |reason: &str| loop {
            let (why, socket) = next();
            if why == reason {
                break socket;
            }
        };
        // Said before each wait, so the hang guard's end has a place.
        let step = |what: &str| eprintln!("wake locks: {what}");
        fn send(from: &Connection, to: &str, path: &str, interface: &str, member: &str, body: &(impl serde::Serialize + DynamicType)) -> std::num::NonZeroU32 {
            let call = Message::method_call(path, member).unwrap().destination(to).unwrap().interface(interface).unwrap().build(body).unwrap();
            from.send(&call).unwrap();
            call.primary_header().serial_num()
        }
        let handle = |i: u32| format!("{}/request/example/t{i}", portal::PATH);
        let inhibit = |from: &Connection, handle: &str, reason: &'static str| {
            let handle = zbus::zvariant::ObjectPath::try_from(handle).unwrap();
            send(from, portal::NAME, portal::PATH, INHIBIT, "Inhibit", &(handle, "", "", IDLE, HashMap::from([("reason", portal::value(reason))])))
        };
        let close = |from: &Connection, handle: &str| Proxy::new(from, portal::NAME, handle.to_owned(), REQUEST).unwrap().call::<_, _, ()>("Close", &());
        let ask = |from: &Connection, app: &'static str| {
            let saver = Proxy::new_owned(from.clone(), SAVER, "/org/freedesktop/ScreenSaver", SAVER).unwrap();
            std::thread::spawn(move || saver.call::<_, _, u32>("Inhibit", &(app, "")).unwrap())
        };
        // Returns once the portal has dealt with the departure. It takes
        // them in order, and a witness who leaves next has lost its hold.
        let leave = |who: Connection| {
            let (watching, witness) = (connect(), connect());
            let names = zbus::blocking::fdo::DBusProxy::new(&watching).unwrap();
            let mut changes = names.receive_name_owner_changed().unwrap();
            let held = ask(&witness, "Witness");
            let mut hold = asked("Witness");
            hold.grant();
            held.join().unwrap();
            let name = who.unique_name().unwrap().to_string();
            who.close().unwrap();
            assert!(changes.any(|change| change.args().is_ok_and(|args| args.name().as_str() == name && args.new_owner().is_none())));
            witness.close().unwrap();
            hold.released();
        };
        let owner = connect();
        let saver = Proxy::new(&owner, SAVER, "/ScreenSaver", SAVER).unwrap();

        // app_server never answers this one (checked at the end).
        let unanswered = ask(&owner, "Stuck");
        let stuck = asked("Stuck");

        step("a hold lasts until UnInhibit");
        let cookie = ask(&owner, "Player");
        let mut wanted = asked("Player");
        wanted.grant();
        let cookie = cookie.join().unwrap();
        assert_ne!(cookie, 0);
        assert!(wanted.held(), "let go while it was wanted");
        saver.call::<_, _, ()>("UnInhibit", &cookie).unwrap();
        wanted.released();

        step("a program leaves while app_server is answering");
        let caller = connect();
        send(&caller, SAVER, "/ScreenSaver", SAVER, "Inhibit", &("sdl-freerdp", "RDP session running"));
        let mut early = asked("sdl-freerdp: RDP session running");
        leave(caller);
        early.grant();
        early.released();

        // The portal can hear that they left before it has taken up their
        // calls. That is a race, so there are many of them.
        step("programs leave as soon as they have asked");
        for _ in 0..200 {
            let caller = connect();
            send(&caller, SAVER, "/ScreenSaver", SAVER, "Inhibit", &("Gone", ""));
            caller.close().unwrap();
        }
        let after = ask(&owner, "After them");
        let mut gone = Vec::new();
        let mut wanted = loop {
            let (why, mut socket) = next();
            socket.grant();
            if why != "Gone" {
                break socket;
            }
            gone.push(socket);
        };
        gone.into_iter().for_each(Asked::released);
        assert!(wanted.held(), "let go while it was wanted");
        saver.call::<_, _, ()>("UnInhibit", &after.join().unwrap()).unwrap();
        wanted.released();

        step("an app closes its request while app_server is answering");
        let frontend = connect();
        inhibit(&frontend, &handle(0), "Call");
        let mut early = asked("Call");
        close(&frontend, &handle(0)).expect("Close reaches a request that app_server hasn't answered");
        early.grant();
        early.released();

        step("the Close is right behind the Inhibit");
        let mut replies = MessageIterator::from(&frontend);
        for i in 1..=50 {
            inhibit(&frontend, &handle(i), "Closed at once");
            let closing = send(&frontend, portal::NAME, &handle(i), REQUEST, "Close", &());
            let reply = replies.by_ref().map(Result::unwrap).find(|m| m.header().reply_serial() == Some(closing)).unwrap();
            assert_eq!(reply.message_type(), Type::MethodReturn, "a Close right behind its Inhibit found no request");
        }
        drop(replies);

        // The next frontend can use the same handle.
        step("the frontend stops, and nobody is left to close its requests");
        inhibit(&frontend, &handle(51), "Film");
        let mut orphan = asked("Film");
        orphan.grant();
        leave(frontend);
        orphan.released();
        let frontend = connect();
        inhibit(&frontend, &handle(51), "Film");
        let mut wanted = asked("Film");
        wanted.grant();
        assert!(wanted.held(), "let go while it was wanted");
        close(&frontend, &handle(51)).unwrap();
        wanted.released();

        // The portal can hear that they left while it exports a request.
        // That is a race too, and more likely while other objects come and
        // go. A request left at its handle keeps the next frontend from
        // using it.
        step("frontends leave as soon as they have asked");
        let busy = AtomicBool::new(true);
        std::thread::scope(|scope| {
            for path in ["/busy/a", "/busy/b"] {
                let (busy, server) = (&busy, backend.object_server());
                scope.spawn(move || {
                    while busy.load(Ordering::Relaxed) {
                        server.at(path, Held { holds: Holds::default(), cookie: 0 }).unwrap();
                        server.remove::<Held, _>(path).unwrap();
                    }
                });
            }
            for n in 0..400 {
                let frontend = connect();
                for i in 0..4 {
                    inhibit(&frontend, &handle(100 + 4 * n + i), "Gone");
                }
                frontend.close().unwrap();
            }
            leave(connect());
            busy.store(false, Ordering::Relaxed);
        });
        for i in 100..1700 {
            let request = Proxy::new(&owner, portal::NAME, handle(i), "org.freedesktop.DBus.Introspectable").unwrap();
            while request.call::<_, _, String>("Introspect", &()).is_ok() {}
        }

        // Calls ahead of it have the portal busy, and more than zbus queues
        // are there behind it once it is taken up. A reply from the bus
        // would be behind them all.
        step("calls queue up behind a CreateMonitor");
        let mut replies = MessageIterator::from(&frontend);
        let (request, session) = (handle(52), format!("{}/session/example/t52", portal::PATH));
        let path = |p: &str| OwnedObjectPath::try_from(p.to_owned()).unwrap();
        let ping = || send(&frontend, portal::NAME, portal::PATH, "org.freedesktop.DBus.Peer", "Ping", &());
        for _ in 0..500 {
            ping();
        }
        send(&frontend, portal::NAME, portal::PATH, INHIBIT, "CreateMonitor", &(path(&request), path(&session), "", ""));
        for _ in 0..500 {
            ping();
        }
        let last = ping();
        replies.find(|m| m.as_ref().unwrap().header().reply_serial() == Some(last)).unwrap().unwrap();

        step("app_server never answers");
        assert_eq!(unanswered.join().unwrap(), 0, "a hold that app_server never granted has no cookie");
        stuck.released();

        // The workers run what they are given in order, 500 at a time at
        // most, so nothing gets past these until they are let go.
        let all_busy = || {
            let (done, wait) = async_channel::bounded::<()>(1);
            for _ in 0..600 {
                let wait = wait.clone();
                blocking::unblock(move || _ = wait.recv_blocking()).detach();
            }
            done
        };
        // What app_server is asked for up to `last`, which is asked now.
        let asked_until = |last: &'static str| {
            let cookie = ask(&owner, last);
            let mut reasons = Vec::new();
            loop {
                let (why, mut hold) = next();
                if why == last {
                    hold.grant();
                    saver.call::<_, _, ()>("UnInhibit", &cookie.join().unwrap()).unwrap();
                    hold.released();
                    break reasons;
                }
                reasons.push(why);
            }
        };

        step("holds end while they wait for a worker");
        let workers = all_busy();
        for i in 60..80 {
            inhibit(&frontend, &handle(i), "Ended in the queue");
        }
        for i in 60..80 {
            close(&frontend, &handle(i)).unwrap();
        }
        drop(workers);
        assert!(!asked_until("After the queue").iter().any(|why| why == "Ended in the queue"), "app_server was asked for a hold that had ended");

        // The portal's request is taken up first, so its time is over too
        // when the program is answered.
        step("every worker is busy until it is too late");
        let workers = all_busy();
        inhibit(&frontend, &handle(80), "Too late");
        Proxy::new(&frontend, portal::NAME, portal::PATH, "org.freedesktop.DBus.Peer").unwrap().call::<_, _, ()>("Ping", &()).unwrap();
        assert_eq!(ask(&owner, "Too late").join().unwrap(), 0, "a hold that was never granted has no cookie");
        drop(workers);
        assert!(!asked_until("After the time limit").iter().any(|why| why == "Too late"), "app_server was asked for a hold too late");
        close(&frontend, &handle(80)).expect("the request stays until its Close");
    }
}
