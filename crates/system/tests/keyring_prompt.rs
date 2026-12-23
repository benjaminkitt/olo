//! `keyring_prompt::ask_password` on a private bus, with a prompter this
//! test plays by hand.

#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    collections::HashMap,
    io::{Read as _, Write as _},
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use olo_system::keyring_prompt::{NoAnswer, Props, SYSTEM_NAME, ask_password};
use zbus::{
    Address, Message,
    address::transport::{Transport, Unix, UnixSocket},
    blocking::{Connection, MessageIterator, connection::Builder, fdo::DBusProxy},
    fdo::{ReleaseNameReply, RequestNameFlags},
    names::WellKnownName,
    zvariant::{ObjectPath, OwnedValue},
};

/// Ends a broken test, and nothing else.
const HANG_GUARD: Duration = Duration::from_secs(75);
const CALLBACK: &str = "org.gnome.keyring.internal.Prompter.Callback";
/// A prompter's half of gcr's key exchange. (Its public key is 2.)
const EXCHANGE: &str = "[sx-aes-1]\npublic=Ag==\n";

type Asked = mpsc::Receiver<Result<bool, NoAnswer>>;

fn address(socket: &Path) -> String {
    Address::new(Transport::Unix(Unix::new(UnixSocket::File(socket.to_owned())))).to_string()
}

/// A folder whose path a bus address can say as it is. zbus escapes any other
/// byte, and doesn't undo that when it reads the address. (`TMPDIR` may be any
/// path.)
fn folder(prefix: &str, limit: usize) -> tempfile::TempDir {
    let root = test_dir::root();
    if root.to_str().is_some_and(|r| r.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.*\\".contains(c))) {
        test_dir::with_limit(prefix, limit)
    } else {
        test_dir::create(Path::new("/var/tmp"), prefix, 6)
    }
}

/// Runs `test` in a child process, with the socket of its session bus: the
/// environment names it, and can't be changed in this process, which has
/// other threads. (The child only as this starts it, never by a value a test
/// run inherited.)
fn with_a_bus_of_its_own(test: impl FnOnce(&Path)) {
    const CHILD: &str = "OLO_TEST_KEYRING_BUS";
    let args = ["--exact", std::thread::current().name().unwrap(), "--include-ignored", "--nocapture"].map(str::to_owned);
    let given = std::env::var(CHILD).unwrap_or_default();
    if let Some(socket) = given.strip_prefix(&format!("{}:", std::os::unix::process::parent_id())).map(PathBuf::from)
        && std::env::args().skip(1).eq(args.clone())
        && std::env::var("DBUS_SESSION_BUS_ADDRESS").is_ok_and(|a| a == address(&socket))
    {
        return test(&socket);
    }
    let dir = folder("keyring-prompt-", 90);
    let socket = dir.path().join("bus");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(args)
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", address(&socket))
        .env(CHILD, format!("{}:{}", std::process::id(), socket.to_str().unwrap()))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut said = Vec::new();
        let _ = out.read_to_end(&mut said);
        tx.send(String::from_utf8_lossy(&said).into_owned())
    });
    let said = rx.recv_timeout(HANG_GUARD);
    if said.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert!(status.success() && said.as_ref().is_ok_and(|s| s.contains(" 1 passed;")), "{status}: {said:?}");
}

struct Bus {
    address: String,
}

impl Bus {
    fn start(socket: &Path) -> Bus {
        let address = address(socket);
        let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        std::thread::spawn(move || zbus::block_on(bus.run()));
        Bus { address }
    }

    fn connect(&self) -> Connection {
        Builder::address(self.address.as_str()).unwrap().method_timeout(HANG_GUARD).build().unwrap()
    }

    /// Each connection's name as it leaves the bus.
    fn leaving(&self) -> mpsc::Receiver<String> {
        let conn = self.connect();
        let changes = DBusProxy::new(&conn).unwrap().receive_name_owner_changed().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for change in changes {
                let args = change.args().unwrap();
                if args.new_owner().is_none() && tx.send(args.name().to_string()).is_err() {
                    return;
                }
            }
        });
        rx
    }
}

/// What [`ask`] says to the bus and hears of it goes through here, so a test
/// can come between.
struct Line {
    /// Each asker's connection.
    askers: mpsc::Receiver<UnixStream>,
    /// A `BeginPrompting` is held here, as the bus holds one while the
    /// session's agent starts.
    held: mpsc::Receiver<()>,
    /// Lets them all go on.
    go_on: mpsc::Sender<()>,
}

impl Line {
    /// At `socket`, to a bus of its own behind it.
    fn start(socket: &Path) -> (Line, Bus) {
        let behind = socket.with_extension("behind");
        let bus = Bus::start(&behind);
        let front = UnixListener::bind(socket).unwrap();
        let ((asker, askers), (hold, held), (go_on, going)) = (mpsc::channel(), mpsc::channel(), mpsc::channel());
        std::thread::spawn(move || {
            let going = std::sync::Arc::new(std::sync::Mutex::new(going));
            for here in front.incoming().map(Result::unwrap) {
                let there = UnixStream::connect(&behind).unwrap();
                let (mut from, mut to) = (here.try_clone().unwrap(), there.try_clone().unwrap());
                let (hold, going) = (hold.clone(), going.clone());
                std::thread::spawn(move || {
                    const BEGIN: &[u8] = b"BeginPrompting";
                    let (mut said, mut seen) = ([0; 4096], Vec::new());
                    while let Ok(n @ 1..) = from.read(&mut said) {
                        // (Also where it came in two parts.)
                        seen.extend_from_slice(&said[..n]);
                        let begins = seen.windows(BEGIN.len()).any(|w| w == BEGIN);
                        seen.drain(..if begins { seen.len() } else { seen.len().saturating_sub(BEGIN.len() - 1) });
                        if begins {
                            let _ = hold.send(());
                            // (Its sender gone, nothing is held any more.)
                            let _ = going.lock().unwrap().recv();
                        }
                        if to.write_all(&said[..n]).is_err() {
                            return;
                        }
                    }
                });
                asker.send(here.try_clone().unwrap()).unwrap();
                std::thread::spawn(move || std::io::copy(&mut &there, &mut &here));
            }
        });
        (Line { askers, held, go_on }, bus)
    }
}

/// `ask_password` on a thread of its own: whether it had a password.
fn ask() -> Asked {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(ask_password(&Props::default(), "", |_| true).map(|p| p.is_some())));
    rx
}

struct Prompter {
    conn: Connection,
    calls: mpsc::Receiver<Message>,
}

impl Prompter {
    fn new(bus: &Bus) -> Prompter {
        let conn = bus.connect();
        let messages = MessageIterator::from(&conn);
        let (tx, calls) = mpsc::channel();
        std::thread::spawn(move || {
            for message in messages.map_while(Result::ok) {
                if message.message_type() == zbus::message::Type::MethodCall && tx.send(message).is_err() {
                    return;
                }
            }
        });
        DBusProxy::new(&conn).unwrap().request_name(WellKnownName::try_from(SYSTEM_NAME).unwrap(), RequestNameFlags::DoNotQueue.into()).unwrap();
        Prompter { conn, calls }
    }

    fn called(&self, member: &str) -> Message {
        let call = self.calls.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("no {member}"));
        assert_eq!(call.header().member().unwrap().as_str(), member);
        call
    }

    fn answer(&self, call: &Message) {
        self.conn.reply(&call.header(), &()).unwrap();
    }

    /// Call the asker back, on the object its `BeginPrompting` named.
    fn tell<B: serde::Serialize + zbus::zvariant::DynamicType>(&self, begun: &Message, interface: &str, method: &str, body: &B) {
        let callback: ObjectPath<'_> = begun.body().deserialize::<(ObjectPath<'_>,)>().unwrap().0.into_owned();
        self.conn.call_method(Some(sender(begun).as_str()), callback, Some(interface), method, body).unwrap();
    }

    /// Ready for the question.
    fn show(&self, begun: &Message) {
        self.tell(begun, CALLBACK, "PromptReady", &("", HashMap::<String, OwnedValue>::new(), EXCHANGE));
    }
}

fn sender(call: &Message) -> String {
    call.header().sender().unwrap().to_string()
}

fn lost(asked: &Asked) {
    let answer = asked.recv_timeout(HANG_GUARD).expect("still waiting for a prompter that is gone");
    assert!(matches!(answer, Err(NoAnswer::Lost(_))), "{answer:?}");
}

/// olo-secrets waited for good, with no prompt and nothing said, when the
/// agent ended with its prompt up. What the person is told then depends on
/// whether there was an agent at all.
#[test]
fn no_one_waits_for_a_prompter_that_is_gone() {
    with_a_bus_of_its_own(|socket| {
        let bus = Bus::start(socket);
        let leaving = bus.leaving();
        // (The asker's connection goes with its prompt.)
        let left = |begun: &Message| while leaving.recv_timeout(HANG_GUARD).expect("the asker's connection is still open") != sender(begun) {};

        // None at all, on a bus that starts nothing.
        let answer = ask().recv_timeout(HANG_GUARD).expect("waits for no prompter");
        assert!(matches!(answer, Err(NoAnswer::NotAsked(_))), "{answer:?}");

        // Gone before it answers the call.
        let prompter = Prompter::new(&bus);
        let asked = ask();
        let begun = prompter.called("BeginPrompting");
        prompter.conn.close().unwrap();
        lost(&asked);
        left(&begun);

        // Gone right after.
        let prompter = Prompter::new(&bus);
        let asked = ask();
        let begun = prompter.called("BeginPrompting");
        prompter.answer(&begun);
        prompter.conn.close().unwrap();
        lost(&asked);
        left(&begun);

        // Gone with its prompt up.
        let prompter = Prompter::new(&bus);
        let asked = ask();
        let begun = prompter.called("BeginPrompting");
        prompter.answer(&begun);
        prompter.show(&begun);
        prompter.answer(&prompter.called("PerformPrompt"));
        prompter.conn.close().unwrap();
        lost(&asked);
        left(&begun);

        // There, but it won't.
        let prompter = Prompter::new(&bus);
        let asked = ask();
        let begun = prompter.called("BeginPrompting");
        prompter.conn.reply_error(&begun.header(), "org.freedesktop.DBus.Error.Failed", &"no").unwrap();
        lost(&asked);
        left(&begun);
    });
}

/// As above, when it is the bus that goes.
#[test]
fn no_one_waits_on_a_bus_that_is_gone() {
    with_a_bus_of_its_own(|socket| {
        let (line, bus) = Line::start(socket);
        drop(line.go_on);
        let prompter = Prompter::new(&bus);
        let asked = ask();
        let begun = prompter.called("BeginPrompting");
        prompter.answer(&begun);
        prompter.show(&begun);
        prompter.answer(&prompter.called("PerformPrompt"));
        // (It answers this once it has that, and waits for the person.)
        prompter.tell(&begun, "org.freedesktop.DBus.Peer", "Ping", &());
        line.askers.recv().unwrap().shutdown(Shutdown::Both).unwrap();
        lost(&asked);
    });
}

/// The bus holds `BeginPrompting` while the session's agent starts: here
/// until a call made after it with the limit other calls have (`bus.rs`:
/// 10 s) has been given up. A prompter that is there has that limit too,
/// from when it takes the name, also if it drops it again: one that hung
/// kept olo-secrets waiting, and from becoming its new version at an upgrade.
#[ignore = "live: waits out a call's 10 s limit, twice"]
#[test]
fn a_slow_agent_still_gets_to_ask() {
    with_a_bus_of_its_own(|socket| {
        let (line, bus) = Line::start(socket);
        let early = [ask(), ask()];
        for _ in &early {
            line.held.recv_timeout(HANG_GUARD).expect("nobody asked");
        }
        let deaf = bus.connect();
        let limited = Builder::address(bus.address.as_str()).unwrap().method_timeout(Duration::from_secs(10)).build().unwrap();
        let unanswered = limited.call_method(deaf.unique_name().map(|n| n.as_str()), "/", None::<&str>, "Never", &());
        assert!(matches!(&unanswered, Err(zbus::Error::InputOutput(e)) if e.kind() == std::io::ErrorKind::TimedOut), "{unanswered:?}");

        let prompter = Prompter::new(&bus);
        drop(line.go_on);
        let begun = prompter.called("BeginPrompting");
        let _unanswered = prompter.called("BeginPrompting");
        let late = ask();
        let _unanswered = prompter.called("BeginPrompting");
        prompter.answer(&begun);
        prompter.show(&begun);
        let _unanswered = prompter.called("PerformPrompt");
        // (It has the other two calls all the same.)
        let dropped = DBusProxy::new(&prompter.conn).unwrap().release_name(WellKnownName::try_from(SYSTEM_NAME).unwrap()).unwrap();
        assert_eq!(dropped, ReleaseNameReply::Released);
        for asked in early.iter().chain([&late]) {
            lost(asked);
        }
    });
}
