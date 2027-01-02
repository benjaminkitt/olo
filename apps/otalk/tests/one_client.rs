//! Only one Olo Rex Client runs at a time on a display. Here OTalk's is
//! the real program. `apps/rex/tests/one_client.rs` has the same for the
//! standalone one.

#[path = "../../rex/tests/clients/mod.rs"]
mod clients;

use std::{
    io::{BufRead as _, BufReader, Write as _},
    os::unix::net::UnixListener,
    thread,
    time::Duration,
};

use clients::{
    Home, ONLY_ONE,
    Release::{Older, This},
    opened,
};
use olo_rex_manage::serving::{Client, Serving};

const OTALK: &str = env!("CARGO_BIN_EXE_otalk");

/// What Deskbar's menu runs.
const CLICK: &[&str] = &["bundled", "rex"];

const PANE: &str = "rex://show?host=id%3Aharbor&session=session%3A7&block=block%3A9";

/// A desktop where OTalk is on. Every launch may go ahead.
fn desktop() -> Home {
    let home = Home::new();
    let server = UnixListener::bind(home.path("run/desk.sock")).unwrap();
    thread::spawn(move || {
        for program in server.incoming().flatten() {
            thread::spawn(move || {
                for _ in BufReader::new(&program).lines().map_while(Result::ok) {
                    let _ = writeln!(&program, r#"{{"type":"ok"}}"#);
                }
            });
        }
    });
    home
}

/// The first click on this client installs it. While the standalone client
/// runs it installs nothing, and an alert says which one to quit. Then that
/// one crashes, and the next click opens this one.
#[test]
fn the_first_click_installs_nothing_while_the_standalone_client_runs() {
    let home = desktop();
    let program = home.install(OTALK);
    for release in [Older, This] {
        let _rex = home.other(Client::Standalone, release);
        let before = home.files();
        let mut second = home.open(&program, CLICK);
        let windows = second.shows("the alert", |windows| windows.iter().any(|window| window.contains(ONLY_ONE)));
        let [alert] = &windows[..] else { panic!("{release:?}: {windows:#?}") };
        assert!(alert.contains("The one from Applications is open. Quit it first, then open this one."), "{release:?}: {alert}");
        home.is_untouched(&before);
    }
    let mut otalk = home.open(&program, CLICK);
    otalk.shows("its window", |windows| opened(windows) == 1);
    assert_eq!(home.serving(), Serving { client: Client::Otalk, pid: otalk.pid() });
}

/// A link for this client opens in the standalone one while that runs, and
/// installs nothing. Some links lead to a page that only this client has.
/// The standalone one comes to the front for those, and whatever opened the
/// link hears that it failed.
#[test]
fn a_link_opens_in_the_standalone_client_while_that_runs() {
    let home = desktop();
    let program = home.install(OTALK);
    let rex = home.other(Client::Standalone, This);
    let before = home.files();
    for (link, asked, opens) in [(PANE, &["--focus-block", "harbor", "session:7", "block:9"][..], true), ("rex://host?host_id=harbor&action=edit", &["--show"], false)] {
        let (status, log) = home.open(&program, &["bundled", "rex", link]).ends();
        assert_eq!(status.success(), opens, "{link}: {log}");
        assert_eq!(rex.launch(), asked, "{link}");
    }
    home.is_untouched(&before);
}

/// v2027.01.01 let both clients run. After an upgrade from it with both
/// open, the standalone one goes on. This one ends, and only its log says
/// why. Links still open, in the one that runs. Once that one has gone, a
/// click opens this one with the windows it had, and its hosts are as the
/// person left them. The next time it opens with a single window and the
/// hosts go by the settings, and at login that stays so.
#[test]
fn an_upgrade_with_both_open_keeps_the_windows_for_the_next_start() {
    let home = desktop();
    home.save_hosts();
    let program = home.install(OTALK);
    let mut wait = Duration::ZERO;
    let rex = loop {
        let mut otalk = home.open(&program, CLICK);
        otalk.shows("its window", |windows| opened(windows) == 1);
        assert!(home.open(&program, CLICK).ends().0.success());
        otalk.shows("another window", |windows| opened(windows) == 2);
        otalk.change_hosts();
        thread::sleep(wait);
        let rex = home.other(Client::Standalone, Older);
        otalk.upgrade();
        let (status, log) = otalk.ends();
        assert!(status.success() && log.contains(ONLY_ONE), "{status}\n{log}");
        // (OTalk can't save a window while it checks what that may read,
        // as it does once the window is open. Then this starts over.)
        if log.contains("the next time it opens: 2.") {
            break rex;
        }
        wait += Duration::from_millis(200);
    };
    let (status, log) = home.open(&program, &["open", "rex", PANE]).ends();
    assert!(status.success(), "{log}");
    assert_eq!(rex.launch(), ["--focus-block", "harbor", "session:7", "block:9"]);
    drop(rex);

    let mut otalk = home.open(&program, CLICK);
    otalk.shows("the windows it had", |windows| opened(windows) == 2);
    otalk.has_hosts_as_left();
    otalk.quit();

    let mut otalk = home.open(&program, CLICK);
    otalk.shows("its window", |windows| opened(windows) == 1);
    otalk.has_hosts_as_saved();
    assert!(home.log_in(&program, CLICK).ends().0.success());
    // (Once it takes a launch it has opened all it had to.)
    assert!(home.open(&program, &["open", "rex", "rex://show"]).ends().0.success());
    let windows = otalk.shows("a window", |windows| !windows.is_empty());
    assert_eq!(windows.len(), 1, "{windows:#?}");
}
