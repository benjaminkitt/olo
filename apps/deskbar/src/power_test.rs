//! A private login service. No system or session socket on the machine
//! is visible to the process that asks for sleep.

use super::{Effect, Msg, Power, PowerRequest};
use std::{
    io::{BufRead, BufReader, Read},
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

pub const HANG_GUARD: Duration = Duration::from_secs(75);
const NAME: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
pub const SYSTEM: &str = "unix:path=/fixture/system";
const SESSION: &str = "unix:path=/fixture/session";

#[test]
#[ignore = "live: private login service with olo-bus and bubblewrap"]
fn sleep_in_the_olo_menu() {
    if in_sandbox("sleep", &[]) {
        exercise();
    }
}

/// Runs the test that calls it again in a sandbox whose only buses are
/// its own: true in there, and false out here once it has passed.
pub fn in_sandbox(name: &str, vars: &[(&str, &str)]) -> bool {
    private_bus(name, vars, "/case")
}

fn private_bus(name: &str, vars: &[(&str, &str)], program: &str) -> bool {
    let exe = std::env::current_exe().unwrap();
    if exe == Path::new(program) {
        assert_eq!(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(), SYSTEM);
        assert_eq!(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(), SESSION);
        assert!(!Path::new("/run/dbus/system_bus_socket").try_exists().unwrap());
        return true;
    }
    let deadline = Instant::now() + HANG_GUARD;
    let dir = crate::test_dir::new(name);
    let target = crate::test_live::desktop_target();
    // The PID namespace takes both brokers down even if the guard fires.
    let mut sandbox = Command::new("bwrap");
    sandbox
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/fixture")
        .env("TMPDIR", "/fixture")
        .env("XDG_RUNTIME_DIR", "/fixture")
        .env("DBUS_SYSTEM_BUS_ADDRESS", SYSTEM)
        .env("DBUS_SESSION_BUS_ADDRESS", SESSION)
        .envs(vars.iter().copied())
        .args(["--unshare-all", "--die-with-parent", "--new-session", "--proc", "/proc", "--dev", "/dev", "--dir", "/run"])
        .args(["--ro-bind", "/usr", "/usr", "--symlink", "usr/lib64", "/lib64", "--symlink", "usr/lib", "/lib"])
        .args(["--ro-bind", "/etc", "/etc", "--bind"])
        .arg(dir.path())
        .arg("/fixture")
        .arg("--ro-bind")
        .arg(target.join("debug/olo-bus"))
        .arg("/broker");
    if program == "/olo-polkit-agent" {
        sandbox.arg("--ro-bind").arg(&exe).arg("/olo-deskbar");
    }
    let mut child = sandbox.arg("--ro-bind").arg(exe).args([program, "--chdir", "/fixture", "--", program, "--ignored", "--exact", std::thread::current().name().unwrap()]).spawn().unwrap();
    assert!(test_child::wait(&mut child, deadline).success());
    false
}

pub struct Broker(Child);

impl Broker {
    pub fn start(address: &str) -> Self {
        let mut bus = Self(Command::new("/broker").args([address, "--ready", "--with-parent"]).stdout(Stdio::piped()).spawn().unwrap());
        assert_eq!(BufReader::new(bus.0.stdout.take().unwrap()).lines().next().unwrap().unwrap(), "ready");
        bus
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct State {
    calls: usize,
    locks: Vec<(Lock, UnixStream)>,
    answer: Option<Refusal>,
    old: bool,
    hide_locks: bool,
    old_block_reply: bool,
    stall: Option<&'static str>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop")]
enum Refusal {
    #[zbus(error)]
    Bus(zbus::Error),
    #[zbus(name = "DBus.Error.AccessDenied")]
    Denied(String),
    #[zbus(name = "login1.BlockedByInhibitorLock")]
    Blocked(String),
    #[zbus(name = "PolicyKit1.Error.Cancelled")]
    Cancelled(String),
}

const BLOCKED: &str = "Operation denied due to active block inhibitor";
type Lock = (String, String, String, String, u32, u32);

mod prompts {
    use super::*;
    use olo_system::polkit::{Agent, Event, Subject};
    use std::{collections::HashMap, sync::OnceLock};
    use zbus::{Connection, message::Header, zvariant::OwnedValue};

    type Identity = (String, HashMap<String, OwnedValue>);
    type Target = Arc<OnceLock<(String, String)>>;

    struct Authority(Target);

    #[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl Authority {
        fn register_authentication_agent(&self, _subject: Identity, _locale: &str, path: &str, #[zbus(header)] header: Header<'_>) {
            self.0.set((header.sender().unwrap().to_string(), path.to_owned())).unwrap();
        }
    }

    // The login service reports the same denial whether or not the
    // person pressed Cancel. Only the agent saw the button.
    const CASES: &[(Power, &str, &str)] = &[
        (Power::Sleep, "suspend-ignore-inhibit", "cancel"),
        (Power::Restart, "reboot-multiple-sessions", "cancel"),
        (Power::ShutDown, "power-off", "cancel"),
        (Power::Sleep, "suspend", "drop"),
        (Power::Sleep, "reboot", "other action"),
        (Power::Sleep, "suspend", "no subject"),
        (Power::Sleep, "suspend", "other subject"),
        (Power::Sleep, "suspend", "another caller"),
        (Power::Sleep, "suspend", "wait"),
        (Power::Sleep, "suspend", "previous prompt"),
    ];

    struct Login {
        target: Target,
        step: std::sync::atomic::AtomicUsize,
    }

    impl Login {
        async fn deny(&self, conn: &Connection, header: Header<'_>) -> Result<(), Refusal> {
            let i = self.step.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (_, action, cookie) = CASES[i];
            let action = format!("org.freedesktop.login1.{action}");
            let caller = std::process::id() + u32::from(cookie == "another caller");
            let mut details = HashMap::from([("polkit.caller-pid", caller.to_string())]);
            if cookie != "no subject" {
                let sender = header.sender().unwrap().as_str();
                let pid: u32 =
                    conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetConnectionUnixProcessID", &(sender,)).await?.body().deserialize()?;
                details.insert("polkit.subject-pid", (pid + u32::from(cookie == "other subject")).to_string());
            }
            let body = (action, "Test power prompt", "", details, cookie, Vec::<Identity>::new());
            let (target, path) = self.target.get().unwrap();
            let reply = conn.call_method(Some(target.as_str()), path.as_str(), Some("org.freedesktop.PolicyKit1.AuthenticationAgent"), "BeginAuthentication", &body).await;
            assert!(matches!(reply, Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.PolicyKit1.Error.Cancelled"));
            Err(Refusal::Denied("Access denied".into()))
        }
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Login {
        async fn suspend(&self, _interactive: bool, #[zbus(connection)] conn: &Connection, #[zbus(header)] header: Header<'_>) -> Result<(), Refusal> {
            self.deny(conn, header).await
        }
        async fn reboot(&self, _interactive: bool, #[zbus(connection)] conn: &Connection, #[zbus(header)] header: Header<'_>) -> Result<(), Refusal> {
            self.deny(conn, header).await
        }
        async fn power_off(&self, _interactive: bool, #[zbus(connection)] conn: &Connection, #[zbus(header)] header: Header<'_>) -> Result<(), Refusal> {
            self.deny(conn, header).await
        }
    }

    #[test]
    #[ignore = "live: private PolicyKit agent and login service with olo-bus and bubblewrap"]
    fn only_dismissing_this_power_prompt_skips_the_refusal_alert() {
        let test = "power_test::prompts::only_dismissing_this_power_prompt_skips_the_refusal_alert";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_POWER_ASKER", test, args: &["--ignored", "--exact", test] };
        if invocation.is_child() {
            assert_eq!(std::env::current_exe().unwrap(), Path::new("/olo-deskbar"));
            assert_eq!(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(), SYSTEM);
            assert!(!Path::new("/run/dbus/system_bus_socket").try_exists().unwrap());
            let mut results = Vec::new();
            for &(action, _, cookie) in CASES {
                let timeout = Duration::from_secs(if cookie == "wait" { 1 } else { 5 });
                results.push(action.request(timeout));
            }
            for ((_, _, cookie), result) in CASES.iter().zip(results) {
                let expected = match *cookie {
                    "cancel" => None,
                    "wait" => Some(olo_kit::tr!("the login service didn’t answer in time").to_owned()),
                    _ => Some(olo_kit::tr!("you don’t have permission").to_owned()),
                };
                assert_eq!(result, expected, "{cookie}");
            }
            return;
        }
        if !private_bus("power-prompt", &[], "/olo-polkit-agent") {
            return;
        }
        let (_session, _system) = (Broker::start(SESSION), Broker::start(SYSTEM));
        let target = Target::default();
        let _login = zbus::blocking::connection::Builder::address(SYSTEM)
            .unwrap()
            .name(NAME)
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(PATH, Login { target: target.clone(), step: Default::default() })
            .unwrap()
            .serve_at("/org/freedesktop/PolicyKit1/Authority", Authority(target))
            .unwrap()
            .build()
            .unwrap();
        let waiting = Mutex::new(None::<olo_system::polkit::Request>);
        let _agent = Agent::register(Subject::Session("private".into()), move |event| {
            let Event::Begin(request) = event else { return };
            match request.cookie.as_str() {
                "drop" => {}
                "wait" => *waiting.lock().unwrap() = Some(request),
                "previous prompt" => waiting.lock().unwrap().take().unwrap().finish(false),
                _ => request.finish(false),
            }
        })
        .unwrap();
        let mut child = invocation.prepare(&mut Command::new("/olo-deskbar")).spawn().unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(60)).success());
    }
}

struct Login(Arc<Mutex<State>>);

fn held(mut peer: &UnixStream) -> bool {
    matches!(peer.read(&mut [0]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Login {
    fn probe(&self) -> String {
        "private login service".into()
    }

    fn inhibit(&self, what: String, who: String, why: String, mode: String) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        let mut state = self.0.lock().unwrap();
        if state.old && mode == "block-weak" {
            return Err(zbus::fdo::Error::InvalidArgs("Invalid mode specification block-weak".into()));
        }
        let (lock, peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        state.locks.push(((what, who, why, mode, 1000, 42), peer));
        Ok(OwnedFd::from(lock).into())
    }

    async fn list_inhibitors(&self) -> zbus::fdo::Result<Vec<Lock>> {
        if self.0.lock().unwrap().stall == Some("ListInhibitors") {
            std::future::pending::<()>().await;
        }
        let state = self.0.lock().unwrap();
        if state.hide_locks {
            return Err(zbus::fdo::Error::AccessDenied("No access to locks".into()));
        }
        Ok(state.locks.iter().filter(|(_, fd)| held(fd)).map(|(lock, _)| lock.clone()).collect())
    }

    async fn suspend(&self, interactive: bool) -> Result<(), Refusal> {
        let stall = {
            let mut state = self.0.lock().unwrap();
            state.calls += 1;
            state.stall == Some("Suspend")
        };
        if stall {
            std::future::pending::<()>().await;
        }
        let mut state = self.0.lock().unwrap();
        assert!(interactive);
        // All callers here share a uid. Since systemd 257 a strong
        // block applies even to the user who took it.
        if !state.old && state.locks.iter().any(|((what, _, _, mode, ..), fd)| what.split(':').any(|s| s == "sleep") && mode == "block" && held(fd)) {
            if state.old_block_reply {
                return Err(Refusal::Denied("Access denied due to active block inhibitor".into()));
            }
            return Err(Refusal::Blocked(BLOCKED.into()));
        }
        state.answer.take().map_or(Ok(()), Err)
    }
}

fn exercise() {
    assert_eq!(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(), SYSTEM);
    assert_eq!(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(), SESSION);
    assert!(!Path::new("/run/dbus/system_bus_socket").try_exists().unwrap());
    let (_session, _system) = (Broker::start(SESSION), Broker::start(SYSTEM));
    let state = Arc::new(Mutex::new(State::default()));
    let login = zbus::blocking::connection::Builder::address(SYSTEM).unwrap().name(NAME).unwrap().serve_at(PATH, Login(state.clone())).unwrap().build().unwrap();
    let probe = zbus::blocking::Connection::system().unwrap().call_method(Some(NAME), PATH, Some("org.freedesktop.login1.Manager"), "Probe", &()).unwrap();
    assert_eq!(probe.header().sender().unwrap().as_str(), login.unique_name().unwrap().as_str());
    assert_eq!(probe.body().deserialize::<String>().unwrap(), "private login service");

    let mut request = PowerRequest::default();
    let mut sleep = || {
        let before = state.lock().unwrap().calls;
        let (tx, rx) = mpsc::channel();
        // Two picks before Deskbar handles the first answer.
        let first = tx.clone();
        request.start_with_timeout(Power::Sleep, Duration::from_secs(2), move |msg| first.send(msg).unwrap());
        request.start(Power::Sleep, move |msg| tx.send(msg).unwrap());
        let Msg::PowerAnswer(Power::Sleep, reason) = rx.recv().unwrap() else { panic!("missing sleep answer") };
        assert!(rx.recv().is_err(), "a second request started while waiting");
        assert_eq!(state.lock().unwrap().calls, before + 1);
        match request.finish(Power::Sleep, reason) {
            Some(Effect::PowerFailed(Power::Sleep, alert)) => Some(alert),
            None => None,
            _ => panic!("unexpected effect"),
        }
    };
    assert_eq!(sleep(), None);
    let awake = olo_system::power::stay_awake(true).unwrap();
    assert_eq!(sleep(), None);
    let (wake, woke) = mpsc::channel();
    olo_system::power::watch_wake(move || wake.send(()).unwrap()).unwrap();
    login.emit_signal(None::<&str>, PATH, "org.freedesktop.login1.Manager", "PrepareForSleep", &(false,)).unwrap();
    woke.recv().unwrap();
    {
        let s = state.lock().unwrap();
        assert_eq!(s.locks.len(), 2);
        assert!(s.locks.iter().all(|(_, peer)| held(peer)));
        assert!(s.locks.iter().any(|((what, _, _, mode, ..), _)| what == "idle:handle-lid-switch" && mode == "block"));
        assert!(s.locks.iter().any(|((what, _, _, mode, ..), _)| what == "sleep" && mode == "block-weak"));
    }
    state.lock().unwrap().answer = Some(Refusal::Denied("Access denied".into()));
    assert_eq!(sleep(), Some(Power::Sleep.failure(olo_kit::tr!("you don’t have permission"))));
    state.lock().unwrap().answer = Some(Refusal::Cancelled("Cancelled".into()));
    assert_eq!(sleep(), None);
    let _other = olo_system::power::inhibit("shutdown", "Editor", "Saving", true).unwrap();
    let _delay = olo_system::power::inhibit("sleep", "Backup", "Saving", false).unwrap();
    let writer = olo_system::power::inhibit("sleep:idle", "Writer", "Writing a disc", true).unwrap();
    assert_eq!(sleep(), Some(Power::Sleep.failure(&olo_kit::tr!("{} is preventing it ({})", "Writer", "Writing a disc"))));
    state.lock().unwrap().old_block_reply = true;
    assert_eq!(sleep(), Some(Power::Sleep.failure(&olo_kit::tr!("{} is preventing it ({})", "Writer", "Writing a disc"))));
    state.lock().unwrap().hide_locks = true;
    assert_eq!(sleep(), Some(Power::Sleep.failure(olo_kit::tr!("another program is preventing it"))));
    state.lock().unwrap().old_block_reply = false;
    assert_eq!(sleep(), Some(Power::Sleep.failure(olo_kit::tr!("another program is preventing it"))));
    state.lock().unwrap().hide_locks = false;
    drop(writer);
    let unnamed = olo_system::power::inhibit("sleep", "Disc\n\u{202e}Writer", "", true).unwrap();
    assert_eq!(sleep(), Some(Power::Sleep.failure(&olo_kit::tr!("{} is preventing it", "Disc Writer"))));
    drop(unnamed);
    let long = olo_system::power::inhibit("sleep", "Writer", &"あ".repeat(81), true).unwrap();
    let short = "あ".repeat(79) + "…";
    assert_eq!(sleep(), Some(Power::Sleep.failure(&olo_kit::tr!("{} is preventing it ({})", "Writer", short))));
    drop(long);
    state.lock().unwrap().stall = Some("Suspend");
    let timed_out = Some(Power::Sleep.failure(olo_kit::tr!("the login service didn’t answer in time")));
    assert_eq!(sleep(), timed_out);
    state.lock().unwrap().stall = Some("ListInhibitors");
    state.lock().unwrap().answer = Some(Refusal::Blocked(BLOCKED.into()));
    assert_eq!(sleep(), timed_out);
    state.lock().unwrap().stall = None;
    assert_eq!(sleep(), None);
    drop(awake);
    let start = state.lock().unwrap().locks.len();
    state.lock().unwrap().old = true;
    let _legacy = olo_system::power::stay_awake(false).unwrap();
    let s = state.lock().unwrap();
    assert!(s.locks[start..].iter().any(|((what, _, _, mode, ..), fd)| what == "sleep" && mode == "block" && held(fd)));
    drop(s);
    state.lock().unwrap().answer = Some(Refusal::Denied("Access denied".into()));
    assert_eq!(sleep(), Some(Power::Sleep.failure(olo_kit::tr!("you don’t have permission"))));
    let _other = olo_system::power::inhibit("sleep:idle", "Writer", "Writing a disc", true).unwrap();
    state.lock().unwrap().answer = Some(Refusal::Denied("Access denied".into()));
    assert_eq!(sleep(), Some(Power::Sleep.failure(olo_kit::tr!("you don’t have permission"))));
    state.lock().unwrap().answer = Some(Refusal::Denied("Access denied due to active block inhibitor policy".into()));
    assert_eq!(sleep(), Some(Power::Sleep.failure(olo_kit::tr!("you don’t have permission"))));
}
