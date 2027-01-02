use super::*;
use crate::{
    Hosts,
    serving::{Role, note_start},
};
use olo_xdg::experimental::set_otalk_enabled;
use std::{
    fs::OpenOptions,
    io::{BufRead as _, BufReader, Write as _},
    process::Command,
};
use test_invocation::Invocation;

// (The tests of other programs use the rest of it.)
#[allow(dead_code)]
#[path = "stand_in.rs"]
mod stand_in;
// (The tests of `serving` have it too.)
#[allow(clippy::duplicate_mod)]
#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// Nothing here takes this long unless it never ends.
const GUARD: Duration = Duration::from_secs(60);

/// Runs the calling test in a program of its own, on a desktop of its own
/// that has no Rex client yet. True there. False in the program that
/// started it, once the test has passed.
fn alone() -> bool {
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let alone = Invocation { marker: "OLO_REX_OPEN_TEST", test, args: &["--exact", test, "--nocapture"] };
    if alone.is_child() {
        return true;
    }
    let scratch = tempfile::Builder::new().prefix("rex-open-").tempdir_in("/var/tmp").unwrap();
    let home = scratch.path();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env_clear().env("HOME", home).env("TMPDIR", home).env("PATH", home.join("bin")).env("XDG_RUNTIME_DIR", home.join("run")).env("WAYLAND_DISPLAY", "wayland-9");
    let ran = alone.prepare(&mut command).output().unwrap();
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(ran.status.success() && said.contains("test result: ok. 1 passed;"), "{said}{}", String::from_utf8_lossy(&ran.stderr));
    false
}

#[test]
fn rex_opens_in_the_client_that_runs_else_the_one_used_last_else_one_that_can_start() {
    if !alone() {
        return;
    }
    let opens = |expected: &str, why: &str| {
        let client = open(&Request::Client).unwrap_or_else(|e| panic!("{why}: {e}"));
        assert_eq!(stand_in::started(), expected, "{why}");
        assert_eq!(client == Client::Otalk, expected.starts_with("otalk"), "{why}");
    };
    let (standalone, otalk) = ("olo-rex|--show", "otalk|open|rex|rex://show");

    set_otalk_enabled(true);
    assert_eq!(available(), None, "neither is here");
    stand_in::program("otalk", "");
    opens("otalk|bundled|rex|rex://show", "there is no other client, so OTalk installs its own");
    stand_in::program("olo-rex", "");
    opens(standalone, "the OTalk one isn’t installed");
    stand_in::otalk_app(true, true);
    opens(otalk, "neither has been used");

    note_start(Client::Standalone, false).unwrap();
    opens(standalone, "it was used last");
    let running = Role::take(Client::Otalk, false).unwrap().unwrap();
    opens(otalk, "it runs");
    drop(running);
    note_start(Client::Otalk, false).unwrap();
    let running = Role::take(Client::Standalone, false).unwrap().unwrap();
    opens(standalone, "it runs");
    drop(running);
    opens(otalk, "it was used last");

    for (installed, enabled) in [(true, false), (false, true)] {
        stand_in::otalk_app(installed, enabled);
        opens(standalone, "the person disabled or removed the OTalk one");
    }
    stand_in::otalk_app(true, true);
    set_otalk_enabled(false);
    opens(standalone, "OTalk is off");
    stand_in::remove("olo-rex");
    assert_eq!(available(), None, "OTalk is off and there is no other client");
}

/// With both clients open, a person can have connected a host in either.
/// A request for that host, or for something on it, goes to the client
/// that shows its sessions.
#[test]
fn a_host_opens_in_the_client_that_is_connected_to_it() {
    if !alone() {
        return;
    }
    let socket = |client| own(client, &crate::socket_path()).unwrap().management_socket();
    let answers = |client, hosts: [(&str, &str, Light); 3]| {
        let rows = hosts.map(|(key, name, light)| HostRow { key: key.into(), name: name.into(), light, ..Default::default() }).into();
        let said = [Tell::Hello { protocol: crate::PROTOCOL, version: String::new() }, Tell::Hosts(Hosts { rows })];
        let said = said.map(|tell| serde_json::to_string(&tell).unwrap() + "\n").concat();
        let (listener, lock) = serving::listen(&socket(client), false).unwrap().unwrap();
        std::thread::spawn(move || {
            let _lock = lock;
            for asked in listener.incoming() {
                let mut asked = asked.unwrap();
                let mut line = String::new();
                BufReader::new(&asked).read_line(&mut line).unwrap();
                if serde_json::from_str::<Ask>(&line).unwrap() == Ask::Show(vec![Page::Hosts]) {
                    asked.write_all(said.as_bytes()).unwrap();
                }
            }
        });
    };
    let opens = |request: Request| {
        open(&request).unwrap();
        stand_in::started()
    };
    let host = |host: &str| Request::Host { host: host.into() };

    stand_in::program("olo-rex", "");
    stand_in::otalk_client();
    let _serving = Role::take(Client::Standalone, false).unwrap().unwrap();
    answers(Client::Standalone, [("work", "Studio", Light::Off), ("attic-key", "Attic", Light::On), ("barn", "Barn", Light::Off)]);
    assert_eq!(opens(host("Studio")), "olo-rex|--focus-host|Studio", "no other client runs");
    let stuck = serving::listen(&socket(Client::Otalk), false).unwrap().unwrap();
    assert_eq!(opens(host("Studio")), "olo-rex|--focus-host|Studio", "the other client doesn’t answer");
    drop(stuck);
    answers(Client::Otalk, [("work", "Studio", Light::On), ("attic-key", "Attic", Light::On), ("barn", "Barn", Light::Waiting)]);

    assert_eq!(opens(host("Studio")), "otalk|open|rex|rex://show?host=Studio");
    assert_eq!(opens(host("id:work")), "otalk|open|rex|rex://show?host=id%3Awork");
    assert_eq!(opens(host("work")), "otalk|open|rex|rex://show?host=work", "an old bookmark of Tracker’s");
    assert_eq!(opens(Request::Session { host: "work".into(), session: "7".into() }), "otalk|open|rex|rex://show?host=id%3Awork&session=7");
    assert_eq!(opens(host("Attic")), "olo-rex|--focus-host|Attic", "both are connected");
    assert_eq!(opens(host("Barn")), "olo-rex|--focus-host|Barn", "neither is connected");
    assert_eq!(opens(Request::Client), "olo-rex|--show");
}

/// The OTalk client reads these links in `apps/rex/src/files/activation.rs`,
/// and the standalone one its arguments in `apps/rex/src/lib.rs`.
#[test]
fn each_client_is_asked_in_the_words_it_takes_and_never_for_the_other() {
    if !alone() {
        return;
    }
    let session = || "session:7".to_owned();
    let asked = [
        (Request::Host { host: "Build box & lab".into() }, "--focus-host|Build box & lab", "rex://show?host=Build%20box%20%26%20lab"),
        (Request::Host { host: "id:work".into() }, "--focus-host|id:work", "rex://show?host=id%3Awork"),
        (Request::Session { host: "work".into(), session: session() }, "--session|work|session:7", "rex://show?host=id%3Awork&session=session%3A7"),
        (Request::Pane { host: "work".into(), session: session(), block: "block:9".into() }, "--focus-block|work|session:7|block:9", "rex://show?host=id%3Awork&session=session%3A7&block=block%3A9"),
        (Request::Folder("/home/rae/Été 2026".into()), "--dir|/home/rae/Été 2026", "/home/rae/Été 2026"),
        (Request::Link("rex://settings".into()), "--settings", "rex://settings"),
    ];
    // Nobody has opened the OTalk app yet. The place isn't lost while it
    // installs itself.
    stand_in::program("otalk", "");
    set_otalk_enabled(true);
    for (request, _, otalk) in &asked {
        open(request).unwrap();
        assert_eq!(stand_in::started(), format!("otalk|bundled|rex|{otalk}"));
    }

    stand_in::program("olo-rex", "");
    stand_in::otalk_client();
    for (request, standalone, otalk) in &asked {
        open_in(Client::Standalone, request).unwrap();
        assert_eq!(stand_in::started(), format!("olo-rex|{standalone}"));
        open_in(Client::Otalk, request).unwrap();
        assert_eq!(stand_in::started(), format!("otalk|open|rex|{otalk}"));
    }

    // Nothing starts for what a client can't take.
    for client in [Client::Standalone, Client::Otalk] {
        for request in [Request::Link("https://example.com/".into()), Request::Folder("notes".into())] {
            assert!(matches!(open_in(client, &request), Err(Error::Unsupported)), "{client:?} {request:?}");
        }
    }
    // The other client never stands in for the one that was asked for.
    let host = Request::Host { host: "id:work".into() };
    set_otalk_enabled(false);
    assert!(matches!(open_in(Client::Otalk, &host), Err(Error::OtalkOff)));
    set_otalk_enabled(true);
    stand_in::remove("olo-rex");
    assert!(matches!(open_in(Client::Standalone, &host), Err(Error::Missing)));
    assert_eq!(stand_in::started(), "");
}

#[test]
fn a_client_that_refuses_is_reported_and_one_that_starts_is_never_waited_for() {
    if !alone() {
        return;
    }
    let opened = || {
        let (answer, opened) = mpsc::channel();
        std::thread::spawn(move || answer.send(open(&Request::Client)));
        opened.recv_timeout(GUARD).expect("the launch waited for the client to end")
    };
    assert!(matches!(opened(), Err(Error::Missing)));
    stand_in::program("olo-rex", "exit 3");
    assert!(matches!(opened(), Err(Error::Failed)));

    // This one runs until the test lets go of the pipe.
    let pipe = Path::new(&std::env::var_os("HOME").unwrap()).join("pipe");
    rustix::fs::mkfifoat(rustix::fs::CWD, &pipe, rustix::fs::Mode::RWXU).unwrap();
    let running = OpenOptions::new().read(true).write(true).open(pipe).unwrap();
    stand_in::program("olo-rex", "read -r end < \"$HOME/pipe\"");
    assert!(matches!(opened(), Ok(Client::Standalone)));
    drop(running);
}

/// Preferences and Agent Screens keep a window to the client that opened
/// it. They know that client by the names it gave the window.
#[test]
fn a_clients_own_window_brings_back_that_client_and_no_other() {
    if !alone() {
        return;
    }
    stand_in::program("olo-rex", "");
    stand_in::otalk_client();
    let base = crate::socket_path();
    let named = |scope: &Path| Profile::for_endpoint(Some(scope), &base);
    let opens = |names| open_for(names, &base, &Request::Client).map(|()| stand_in::started());
    let shipped = profile().canonicalize().unwrap().join("rex/terminal");
    for last in [Client::Standalone, Client::Otalk] {
        note_start(last, false).unwrap();
        assert_eq!(opens(named(Profile::standalone())).unwrap(), "olo-rex|--show");
        assert_eq!(opens(named(&shipped)).unwrap(), "otalk|open|rex|rex://show");
        assert_eq!(opens(Profile::Desktop).unwrap().starts_with("otalk"), last == Client::Otalk, "the desktop’s own window has no client of its own");
        // (A personal app, or OTalk in another profile.)
        assert!(matches!(opens(named(Path::new("/home/rae/games/rex/terminal"))), Err(Error::OtherProfile)));
    }
    assert_eq!(stand_in::started(), "");
}

/// What the notification service asks before it starts a client again
/// for a note. Any program can post one.
#[test]
fn a_notification_opens_only_a_client_of_this_desktop_and_only_at_a_place() {
    if !alone() {
        return;
    }
    assert_eq!(entry(Client::Otalk), None, "OTalk hasn’t been used here");
    fs::create_dir_all(profile()).unwrap();
    let shipped = entry(Client::Otalk).unwrap();
    assert_eq!(entry_client(&shipped), Some(Client::Otalk));
    assert_eq!(entry_client("olo-rex.desktop"), Some(Client::Standalone));
    for other in ["olo.otalk.0123456789abcdef01234567", "olo-rex-glance", "rex", ""] {
        assert_eq!(entry_client(other), None, "{other:?}");
    }

    let place = |words: &[&str]| Request::from_args(&words.iter().map(|&word| word.to_owned()).collect::<Vec<_>>());
    assert_eq!(place(&["--show"]), Some(Request::Client));
    assert_eq!(place(&["--focus-host", "work"]), Some(Request::Host { host: "id:work".into() }));
    assert_eq!(place(&["--session", "work", "session:7"]), Some(Request::Session { host: "work".into(), session: "session:7".into() }));
    assert_eq!(place(&["--focus-block", "work", "session:7", "block:9"]), Some(Request::Pane { host: "work".into(), session: "session:7".into(), block: "block:9".into() }));
    for words in [&["--dir", "/etc"][..], &[], &["--show", "--settings"], &["--focus-host"], &["--focus-host", "--settings"], &["--focus-host", "work", "--settings"], &["--session", "work", ""]] {
        assert_eq!(place(words), None, "{words:?}");
    }
}
