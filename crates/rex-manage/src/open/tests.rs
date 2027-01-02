use super::*;
use crate::serving::{Role, note_start};
use olo_xdg::experimental::set_otalk_enabled;
use std::{fs::OpenOptions, process::Command, sync::mpsc};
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
    let running = Role::take(Client::Otalk).unwrap().unwrap();
    opens(otalk, "it runs");
    drop(running);
    note_start(Client::Otalk, false).unwrap();
    let running = Role::take(Client::Standalone).unwrap().unwrap();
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

/// The OTalk client reads these links in `apps/rex/src/files/activation.rs`,
/// and the standalone one its arguments in `apps/rex/src/lib.rs`.
#[test]
fn each_client_is_asked_in_the_words_it_takes() {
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
        (Request::QuickTerminal, "--quick-terminal", "--quick-terminal"),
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
    for client in [Client::Standalone, Client::Otalk] {
        let _running = Role::take(client).unwrap().unwrap();
        for (request, standalone, otalk) in &asked {
            open(request).unwrap();
            let takes = if client == Client::Standalone { format!("olo-rex|{standalone}") } else { format!("otalk|open|rex|{otalk}") };
            assert_eq!(stand_in::started(), takes);
        }
        // Nothing starts for what a client can't take.
        for request in [Request::Link("https://example.com/".into()), Request::Folder("notes".into())] {
            assert!(matches!(open(&request), Err(Error::Unsupported)), "{client:?} {request:?}");
        }
        assert_eq!(stand_in::started(), "");
    }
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

/// Preferences and Agent Screens can have a window with the names of the
/// client that opened it. Since then the person can have quit that client
/// and opened the other one.
#[test]
fn a_clients_own_window_goes_on_with_whichever_client_runs() {
    if !alone() {
        return;
    }
    stand_in::program("olo-rex", "");
    stand_in::otalk_client();
    let base = crate::socket_path();
    let named = |scope: &Path| Profile::for_endpoint(Some(scope), &base);
    let (standalone, otalk) = (named(Profile::standalone()), named(&profile().canonicalize().unwrap().join("rex/terminal")));
    // (A personal app, or OTalk in another profile.)
    let personal = named(Path::new("/home/rae/games/rex/terminal"));
    let opens = |names| open_for(names, &base, &Request::Client).map(|()| stand_in::started());
    for (client, answers, started) in [(Client::Standalone, standalone, "olo-rex|--show"), (Client::Otalk, otalk, "otalk|open|rex|rex://show")] {
        let running = Role::take(client).unwrap().unwrap();
        for window in [standalone, otalk] {
            assert_eq!(endpoint(window, &base), answers.endpoint(&base));
            assert_eq!(opens(window).unwrap(), started);
        }
        assert_eq!(endpoint(personal, &base), personal.endpoint(&base));
        assert!(matches!(opens(personal), Err(Error::OtherProfile)));
        drop(running);
        assert_eq!(endpoint(answers, &base), answers.endpoint(&base), "it can wait there for the client to start");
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
