//! Only one Olo Rex Client runs at a time on a display. Here the standalone
//! one is the real program. `apps/otalk/tests/one_client.rs` has the same
//! for OTalk's.

mod clients;

use std::fs;

use clients::{
    Home, ONLY_ONE,
    Release::{Older, This},
    opened,
};
use olo_rex_manage::serving::{Client, Serving};
use serde_json::{Value, json};

const REX: &str = env!("CARGO_BIN_EXE_olo-rex");

/// A window as this client hands it over.
fn window(host: &str, session: Option<&str>, hidden: bool) -> Value {
    json!({"active_host": host, "active_session": session, "sidebar_collapsed": hidden, "sidebar_width": 240.0})
}

/// Two windows, one of them with its sidebar hidden.
fn both(windows: &[String]) -> bool {
    opened(windows) == 2 && windows.iter().filter(|window| window.contains("Add Host…")).count() == 1
}

/// A person opens this client while OTalk's runs. An alert says which one
/// to quit. This one has changed no file by then, taken no name on the
/// desktop and connected no host.
#[test]
fn opened_beside_otalks_client_it_says_so_and_touches_nothing() {
    let home = Home::new();
    let rex = home.install(REX);
    for release in [Older, This] {
        let _otalk = home.other(Client::Otalk, release);
        let before = home.files();
        let mut second = home.open(&rex, &[]);
        let windows = second.shows("the alert", |windows| windows.iter().any(|window| window.contains(ONLY_ONE)));
        let [alert] = &windows[..] else { panic!("{release:?}: {windows:#?}") };
        assert!(alert.contains("The one from OTalk Apps is open. Quit it first, then open this one."), "{release:?}: {alert}");
        home.is_untouched(&before);
    }
}

/// What a person asks this client to show opens in OTalk's while that one
/// runs. That one stays the client used last.
#[test]
fn a_place_opens_in_otalks_client_while_that_runs() {
    let home = Home::new();
    let rex = home.install(REX);
    let otalk = home.other(Client::Otalk, This);
    let folder = home.path("tides");
    fs::create_dir(&folder).unwrap();
    let before = home.files();
    for (args, place) in [
        (&["--focus-block", "harbor", "session:7", "block:9"][..], "rex://show?host=id%3Aharbor&session=session%3A7&block=block%3A9"),
        (&["--show"], "rex://show"),
        (&["--settings"], "rex://settings"),
        (&["--quick-terminal"], "--quick-terminal"),
        (&["tides"], folder.to_str().unwrap()),
    ] {
        let (status, log) = home.open(&rex, args).ends();
        assert!(status.success(), "{args:?}: {log}");
        assert_eq!(otalk.launch(), [place], "{args:?}");
    }
    home.is_untouched(&before);
}

/// v2027.01.01 let both clients run. After an upgrade from it with both
/// open, this one goes on with its windows, though OTalk's hasn't ended yet.
#[test]
fn an_upgrade_with_both_open_keeps_this_client() {
    let home = Home::new();
    let program = home.install(REX);
    let mut rex = home.open(&program, &[]);
    rex.shows("its window", |windows| opened(windows) == 1);
    assert!(home.open(&program, &["--new-window"]).ends().0.success());
    rex.shows("another window", |windows| opened(windows) == 2);
    rex.choose("app.toggle_sidebar");
    rex.shows("a hidden sidebar", both);

    let _otalk = home.other(Client::Otalk, Older);
    rex.upgrade();
    rex.shows("its windows again", both);
    assert_eq!(home.serving(), Serving { client: Client::Standalone, pid: rex.pid() });
}

/// A person connects one host by hand, and disconnects another that Rex
/// connects to as it starts. An upgrade leaves both so. v2027.01.01 and
/// earlier don't hand over which hosts were connected, so there a window
/// tells of its own.
#[test]
fn an_upgrade_leaves_each_host_as_the_person_had_it() {
    let home = Home::new();
    home.save_hosts();
    let program = home.install(REX);
    let mut rex = home.open(&program, &[]);
    rex.shows("its window", |windows| opened(windows) == 1);
    rex.has_hosts_as_saved();
    rex.change_hosts();
    rex.upgrade();
    rex.shows("its window again", |windows| opened(windows) == 1);
    rex.has_hosts_as_left();
    rex.quit();

    let state = home.path("run/olo-restore-1.json");
    fs::write(&state, json!({"workspaces": [window("harbor", Some("session:7"), false)], "let_go": ["tides"]}).to_string()).unwrap();
    home.start(home.command(&program, &[]).env("OLO_RESTORE", &state)).has_hosts_as_left();
}

/// Olo starts this client while OTalk's runs, again for an upgrade or at
/// login. Nobody asked for a second one, so it ends and only its log says
/// why. Later OTalk's crashes. Then this one opens with the windows it had
/// at the upgrade, and its hosts are as the person left them. The next time
/// it opens with a single window and the hosts go by the settings, and at
/// login that stays so.
#[test]
fn a_client_that_ended_for_the_other_opens_later_with_its_windows() {
    let home = Home::new();
    home.save_hosts();
    let program = home.install(REX);
    let otalk = home.other(Client::Otalk, This);
    let state = home.path("run/olo-restore-1.json");
    let had = json!({"workspaces": [window("local", None, false), window("local", None, true)], "let_go": ["tides"], "connected": ["harbor"]});
    fs::write(&state, had.to_string()).unwrap();
    for second in [home.start(home.command(&program, &[]).env("OLO_RESTORE", &state)), home.log_in(&program, &[])] {
        let (status, log) = second.ends();
        assert!(status.success() && log.contains(ONLY_ONE), "{status}\n{log}");
    }
    drop(otalk);

    let mut rex = home.open(&program, &[]);
    rex.shows("the windows it had", both);
    rex.has_hosts_as_left();
    assert_eq!(home.serving(), Serving { client: Client::Standalone, pid: rex.pid() });
    rex.quit();

    let mut rex = home.open(&program, &[]);
    rex.shows("a window", |windows| opened(windows) == 1);
    rex.has_hosts_as_saved();
    assert!(home.log_in(&program, &[]).ends().0.success());
    // (Once it takes a launch it has opened all it had to.)
    assert!(home.open(&program, &["--show"]).ends().0.success());
    let windows = rex.shows("a window", |windows| !windows.is_empty());
    assert_eq!(windows.len(), 1, "{windows:#?}");
}
