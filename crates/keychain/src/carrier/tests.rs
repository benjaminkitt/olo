//! These tests run copies of this program under the names of Olo's own.
//! The rules rest on what the kernel says about a live process.

use super::*;
use crate::{CliQuery, Request, Response, SshOrigin, app_login::Owner, call, serve, test_dir};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Mutex, MutexGuard, mpsc},
    time::Duration,
};

const ROLE: &str = "OLO_TEST_ROLE";
/// The folder that a carrier claims.
const FOLDER: &str = "OLO_TEST_FOLDER";
/// The `op` that a carrier starts. Without it the carrier asks for keys.
const OP: &str = "OLO_TEST_OP";
/// The OTalk app that a carrier says it is, and asks for a secret as.
const APP: &str = "OLO_TEST_APP";

/// Play the part that the environment names. False in the test itself.
fn played() -> bool {
    let Ok(role) = std::env::var(ROLE) else { return false };
    let say = |said: String| println!("\nanswer: {said}");
    let ask = |request: Request| match call(&request) {
        Ok(Response::Error { ref message }) => message.clone(),
        other => format!("{other:?}"),
    };
    let mut lines = std::io::stdin().lines();
    match role.as_str() {
        // Passwords answers with what it knows about the caller.
        "passwords" => {
            serve(|incoming| {
                let message = match &incoming.host_op {
                    Some(op) => {
                        assert_eq!(op.process.pid, incoming.pid);
                        let carrier = match &op.carrier {
                            Carrier::Rex => "Rex".into(),
                            Carrier::App { name, .. } => format!("{name:?}"),
                            Carrier::Other(_) => "another program".into(),
                        };
                        format!("{} {} through {carrier}", op.label, serde_json::to_string(&op.host).unwrap())
                    }
                    None if incoming.shipped_rex => "shipped".into(),
                    None => incoming.app.as_ref().map_or("unknown".into(), |app| format!("app {}", app.app_id)),
                };
                incoming.reply(Response::Error { message });
            })
            .unwrap();
            say("ready".into());
            while lines.next().is_some() {}
        }
        "carrier" => {
            let claim = std::env::var_os(FOLDER).map(|folder| Shipped::claim(Path::new(&folder)));
            let claimed = if matches!(claim, Some(Ok(_))) { "claimed" } else { "unclaimed" };
            while let Some(Ok(_)) = lines.next() {
                match std::env::var_os(OP) {
                    Some(op) => assert!(Command::new(op).args(std::env::args_os().skip(1)).env(ROLE, "op").status().unwrap().success()),
                    None => {
                        let request = match std::env::var(APP) {
                            Ok(app_id) => {
                                let app = Owner { installation: [7; 16], epoch: 0, app_id, app: "Counter".into() };
                                Request::Reference { reference: "op://Personal/Rex/password".into(), purpose: String::new(), app: Some(app) }
                            }
                            Err(_) => Request::SshKeysFor { origin: SshOrigin { host: "build".into(), address: "jo@build.example".into(), terminal: None, key: None } },
                        };
                        say(format!("{claimed} {}", ask(request)));
                    }
                }
            }
        }
        "op" => say(ask(Request::Cli { query: CliQuery::Accounts })),
        other => panic!("{other}"),
    }
    true
}

struct Desk {
    test: &'static str,
    dir: tempfile::TempDir,
    _alone: MutexGuard<'static, ()>,
}

struct Program {
    child: Child,
    stdin: ChildStdin,
    answers: mpsc::Receiver<String>,
}

impl Desk {
    fn new(test: &'static str, programs: &[&str]) -> Self {
        // A copied program can't start while a child of another test
        // still has the copy open for writing.
        static ALONE: Mutex<()> = Mutex::new(());
        let alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = test_dir::with_limit("carrier-", 107 - "/k.sock".len());
        let this = std::env::current_exe().unwrap();
        for program in programs {
            let copy = dir.path().join(program);
            fs::create_dir_all(copy.parent().unwrap()).unwrap();
            fs::hard_link(&this, &copy).or_else(|_| fs::copy(&this, &copy).map(drop)).unwrap();
        }
        Self { test, dir, _alone: alone }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).into_os_string().into_string().unwrap()
    }

    fn folder(&self, name: &str) -> String {
        let path = self.path(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn start(&self, program: &str, role: &str, vars: &[(&str, &str)]) -> Program {
        let mut child = Command::new(self.path(program))
            .args(["--exact", &format!("carrier::tests::{}", self.test), "--nocapture"])
            .env_clear()
            .env("HOME", self.dir.path())
            .env("XDG_DATA_HOME", self.path("data"))
            .env("OLO_KEYCHAIN_SOCKET", self.path("k.sock"))
            .env(ROLE, role)
            .envs(vars.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (send, answers) = mpsc::channel();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if let Some((_, said)) = line.split_once("answer: ") {
                    let _ = send.send(said.to_owned());
                }
            }
        });
        Program { stdin: child.stdin.take().unwrap(), child, answers }
    }

    fn passwords(&self) -> Program {
        let passwords = self.start("bin/olo-passwords", "passwords", &[]);
        assert_eq!(passwords.answer(), "ready");
        passwords
    }
}

impl Program {
    fn answer(&self) -> String {
        self.answers.recv_timeout(Duration::from_secs(75)).expect("waiting for an answer from a test program")
    }

    fn ask(&mut self) -> String {
        self.stdin.write_all(b"\n").unwrap();
        self.answer()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn only_the_running_shipped_app_speaks_for_hosts() {
    if played() {
        return;
    }
    let desk = Desk::new("only_the_running_shipped_app_speaks_for_hosts", &["bin/olo-passwords", "bin/olo-otalk", "bin/otalk", "elsewhere/olo-otalk"]);
    let _passwords = desk.passwords();
    let rex = desk.folder("data/olo/otalk/rex");
    let app = |program: &str, folder: &str, vars: &[(&str, &str)]| desk.start(program, "carrier", &[&[(FOLDER, folder)][..], vars].concat());
    let mut shipped = app("bin/olo-otalk", &rex, &[]);
    assert_eq!(shipped.ask(), "claimed shipped");
    // Personal apps and other profiles run the same program beside it.
    for folder in ["data/olo/otalk/counter/rex-tools/rex", "profile/rex"] {
        assert_eq!(app("bin/olo-otalk", &desk.folder(folder), &[]).ask(), "unclaimed unknown", "{folder}");
    }
    assert_eq!(desk.start("bin/otalk", "carrier", &[]).ask(), r#"unclaimed Err(Protocol("no reply"))"#);

    // A restarted app waits for the earlier process to exit.
    let mut next = app("bin/olo-otalk", &rex, &[]);
    drop(shipped);
    assert_eq!(next.ask(), "claimed shipped");
    // The app no longer runs from the installed folder.
    fs::rename(&rex, desk.path("removed")).unwrap();
    desk.folder("data/olo/otalk/rex");
    assert_eq!(next.ask(), "claimed unknown");
    drop(next);

    // Each of these can take a lock and is still another app.
    let other = desk.folder("another/olo/otalk/rex");
    assert_eq!(app("bin/olo-otalk", &other, &[("XDG_DATA_HOME", &desk.path("another"))]).ask(), "claimed unknown");
    assert_eq!(app("elsewhere/olo-otalk", &rex, &[]).ask(), "claimed unknown");
    assert_eq!(app("bin/olo-otalk", &rex, &[("OLO_SCREEN", "agent")]).ask(), "claimed unknown");
    assert_eq!(app("bin/otalk", &rex, &[]).ask(), "claimed shipped");
}

#[test]
fn a_host_is_believed_only_from_this_installations_rex() {
    if played() {
        return;
    }
    let desk = Desk::new(
        "a_host_is_believed_only_from_this_installations_rex",
        &["bin/olo-passwords", "bin/olo-rex", "bin/olo-otalk", "bin/olo-notes", "bin/olo-op", "elsewhere/olo-rex", "elsewhere/olo-op"],
    );
    let _passwords = desk.passwords();
    let rex = desk.folder("data/olo/otalk/rex");
    let asked = |program: &str, op: &str, vars: &[(&str, &str)]| desk.start(program, "carrier", &[&[(OP, desk.path(op).as_str())][..], vars].concat()).ask();

    let host = OpHost::Ssh { id: "h-1".into(), user: "jo".into(), hostname: "build.example".into(), port: 2222, key: [7; 32] };
    let json = |host: &OpHost| serde_json::to_string(&OpOrigin { host: Some(host.clone()), app: Some("Counter".into()) }).unwrap();
    let (origin, known) = (json(&host), serde_json::to_string(&host).unwrap());
    let named = [(HOST_LABEL, "build"), (HOST_ORIGIN, origin.as_str())];
    assert_eq!(asked("bin/olo-rex", "bin/olo-op", &named), format!("build {known} through Rex"));
    assert_eq!(asked("bin/olo-otalk", "bin/olo-op", &[&named[..], &[(FOLDER, rex.as_str())]].concat()), format!("build {known} through Rex"));
    assert_eq!(asked("bin/olo-otalk", "bin/olo-op", &named), format!(r#"build {known} through Some("Counter")"#));
    // Anything else can copy the variables.
    for (program, op) in [("bin/olo-notes", "bin/olo-op"), ("elsewhere/olo-rex", "bin/olo-op"), ("bin/olo-rex", "elsewhere/olo-op")] {
        assert_eq!(asked(program, op, &named), "build null through another program", "{program} {op}");
    }

    // A host that proved no key is named by the connection to it.
    let connection = OpHost::Connection { id: [5; 16] };
    let known = serde_json::to_string(&connection).unwrap();
    assert_eq!(asked("bin/olo-rex", "bin/olo-op", &[named[0], (HOST_ORIGIN, &json(&connection))]), format!("build {known} through Rex"));

    // An older Rex gives a name alone. Bad or newer details count for nothing.
    assert_eq!(asked("bin/olo-rex", "bin/olo-op", &named[..1]), "build null through Rex");
    let OpHost::Ssh { id, user, hostname, port, .. } = host.clone() else { unreachable!() };
    let unproved = json(&OpHost::Ssh { id, user, hostname, port, key: [0; 32] });
    let unmade = json(&OpHost::Connection { id: [0; 16] });
    for origin in [unproved.as_str(), &unmade, "{", r#"{"host":"local","app":null,"more":1}"#] {
        assert_eq!(asked("bin/olo-rex", "bin/olo-op", &[named[0], (HOST_ORIGIN, origin)]), "build null through Rex", "{origin}");
    }
    assert_eq!(asked("bin/olo-rex", "bin/olo-op", &[]), "unknown");
}

/// Passwords keeps an approval for the app that asked. Every OTalk app runs
/// one program, and any other Olo program could name an app as well.
#[test]
fn an_app_is_believed_only_from_this_installations_otalk() {
    if played() {
        return;
    }
    let desk = Desk::new("an_app_is_believed_only_from_this_installations_otalk", &["bin/olo-passwords", "bin/olo-otalk", "bin/olo-notes", "elsewhere/olo-otalk"]);
    let _passwords = desk.passwords();
    let asked = |program: &str, vars: &[(&str, &str)]| desk.start(program, "carrier", &[&[(APP, "counter")][..], vars].concat()).ask();
    assert_eq!(asked("bin/olo-otalk", &[]), "unclaimed app counter");
    assert_eq!(asked("bin/olo-otalk", &[("OLO_SCREEN", "agent")]), "unclaimed unknown");
    assert_eq!(asked("bin/olo-otalk", &[(APP, "Not an app ID")]), "unclaimed unknown");
    for program in ["bin/olo-notes", "elsewhere/olo-otalk"] {
        assert_eq!(asked(program, &[]), "unclaimed unknown", "{program}");
    }
}
