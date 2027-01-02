//! The desktop's two clients as a person has them: a process each, with
//! hosts, sockets and locks of its own, on one desktop.

use std::{
    collections::HashMap,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    os::unix::net::{UnixListener as Listener, UnixStream as Stream},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use olo_kit::{Cx, Element, IntoElement, View, WindowOptions, div, instance, lint, store};
use olo_protocol::{Reply, Request};
use olo_rex_client::{SessionSummary, ssh::Verified};
use olo_rex_manage::serving::Serving;
use serde_json::{Value, json};
use test_invocation::Invocation;
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

use super::*;
use crate::{
    hub::{HostRuntime, desktop},
    one_client::Only,
};

#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// Runs the calling test again in a process of its own, on a desktop of its
/// own, and is true there. What a client has belongs to its process.
pub(crate) fn own(setup: impl FnOnce(&mut Command)) -> bool {
    let home = crate::test_dir::with_limit("rex-client-", 60);
    let ran = lint::own_program_with(thread::current().name().unwrap(), |cmd| {
        cmd.env_clear().current_dir(home.path()).env("OLO_HEADLESS", "1").env("WAYLAND_DISPLAY", "wayland-1").env("OLO_REX_RETRY_MS", "50");
        for name in ["LD_LIBRARY_PATH", "OLO_REX_TEST_BIN"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        for name in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            cmd.env(name, home.path());
        }
        cmd.env("PATH", format!("{}/bin:/usr/local/bin:/usr/bin:/bin", home.path().display()));
        // (Nothing listens there. Without it the hub looks for the person's
        // own server.)
        cmd.env("REX_SERVER_SOCKET", home.path().join("none.sock"));
        setup(cmd);
    });
    ran.is_none()
}

/// Longer than any of this takes, unless it never ends.
const GUARD: Duration = Duration::from_secs(20);

pub(crate) fn until<T>(what: &str, mut read: impl FnMut() -> Option<T>) -> T {
    let ends = Instant::now() + GUARD;
    loop {
        if let Some(read) = read() {
            return read;
        }
        assert!(Instant::now() < ends, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// This process, as a client.
struct Running {
    hub: Arc<RexHub>,
    rt: tokio::runtime::Runtime,
    ended: mpsc::Receiver<()>,
    _only: Only,
}

impl Running {
    fn start(only: Only, starts: impl FnOnce() + Send + 'static) -> Self {
        let ended = lint::program_that_ends(move |_| starts());
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        Self { hub: ui::app_hub().expect("the client didn't start"), rt, ended, _only: only }
    }

    fn standalone(starts: impl FnOnce() + Send + 'static) -> Self {
        Self::start(one_client::standalone(&[], None).ok().expect("the other client runs"), starts)
    }

    /// The one in the OTalk profile `name`, which is the desktop's own if
    /// that is `otalk`. None: it isn't to open.
    fn otalk(name: &str) -> Option<Self> {
        let profile = olo_xdg::data_dir().join(name);
        fs::create_dir_all(&profile).unwrap();
        let profile = profile.canonicalize().unwrap();
        let only = one_client::otalk(&profile, &[]).ok()?;
        let rex = HostedRex::prepare(&profile.join("rex/terminal")).unwrap();
        Some(Self::start(only, move || rex.start(&mut Vec::new())))
    }

    /// Connects it to a host over SSH, where one session is. What the host
    /// is asked comes back, for as long as it is connected.
    fn connects(&self, host: &str) -> UnboundedReceiver<(Value, oneshot::Sender<Value>)> {
        let (control, asked) = self.rt.block_on(self.hub.test_requests_at(Some(31)));
        let mut there = HostRuntime::test_connected(host, HashMap::new());
        there.control = Some(control);
        there.verified_ssh = Some(Verified { user: "dev".into(), hostname: format!("{host}.example"), port: 22, key: "ssh-ed25519 AAAA".into() });
        there.session_summaries = vec![SessionSummary { session_id: "s1".into(), label: "Studio".into() }];
        let mut st = self.hub.state.lock().unwrap();
        st.host_order.push(host.into());
        st.hosts.insert(host.into(), there);
        asked
    }

    /// A session ends somewhere. That is one of the changes that have the
    /// palette's index written, by the client that serves.
    fn a_session_ends(&self) {
        let (control, _asked) = self.rt.block_on(self.hub.test_requests_at(Some(31)));
        self.rt.block_on(self.hub.test_event(&control, "session_destroyed", json!({"session_id": "gone"})));
    }

    fn link_to(&self, host: &str) -> String {
        crate::files_sock::reveal_host(&self.hub.state.lock().unwrap().hosts[host]).unwrap()
    }

    /// Whether everybody finds this client: the desktop's programs at each
    /// name they look for, and the hosts by what it tells them.
    fn serves(&self) -> bool {
        let pid = std::process::id();
        let names = [olo_kit::tracker::rex_files_socket(), olo_rex_manage::socket_path(), olo_screen_pane::paths::rex_screens_socket()];
        let answers = |name: &PathBuf| self.rt.block_on(async { UnixStream::connect(name).await.ok()?.peer_cred().ok()?.pid() });
        serving::current() == client().map(|client| Serving { client, pid })
            && names.iter().all(|name| answers(name).is_some_and(|p| p as u32 == pid))
            && desktop::declared(31).iter().any(|entry| entry.keywords.as_ref().is_some_and(|words| words.contains(" serving:")))
    }
}

/// What the files socket answers, asked as Tracker asks it.
fn files(request: Value) -> Option<Value> {
    let mut asks = Stream::connect(olo_kit::tracker::rex_files_socket()).ok()?;
    writeln!(asks, "{request}").ok()?;
    let mut answer = String::new();
    BufReader::new(asks).read_line(&mut answer).ok()?;
    serde_json::from_str(&answer).ok()
}

fn is_connected(host: &str) -> Option<()> {
    (files(json!({"op": "host_state", "host": host}))?["state"] == "connected").then_some(())
}

/// The host of each row that the palette has.
fn palette() -> Vec<String> {
    let rows: Vec<Value> = serde_json::from_slice(&fs::read(olo_xdg::state_dir().join("rex/palette-index.json")).unwrap()).unwrap();
    rows.iter().map(|row| row["host_key"].as_str().unwrap().to_owned()).collect()
}

/// A window with unsaved work in it.
struct Draft(mpsc::Sender<()>);

impl View for Draft {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().into_element()
    }

    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        self.0.send(()).unwrap();
        false
    }
}

/// How the other client's process ends when the first one still runs.
const REFUSED: i32 = 3;

/// What a person copies in a client can be pasted after they quit it, as
/// the process runs on. The other client can't wait for that.
#[test]
fn the_other_client_opens_as_soon_as_this_one_has_quit() {
    let test = thread::current().name().unwrap().to_owned();
    let other = Invocation { marker: "OLO_REX_TEST_OTHER_CLIENT", test: &test, args: &["--exact", &test, "--nocapture"] };
    if other.is_child() {
        return opens();
    }
    if !own(|_| {}) {
        return;
    }
    // (It finds this desktop in the environment.)
    let open_the_other = || other.prepare(&mut Command::new(std::env::current_exe().unwrap())).status().unwrap().code();
    olo_kit::linger_for_tests();
    let (asked, closes) = mpsc::channel();
    let first = Running::standalone(move || {
        // (In this order, as the kit's `run` does it.)
        olo_kit::on_looper_exit(instance::close);
        instance::listen(ui::APP_ID, olo_kit::proxy());
        starts(false);
        ui::init_app(Settings::default());
        olo_kit::open_window(WindowOptions::new("Olo Rex", 300., 200.), |_| Draft(asked));
    });
    let mut build = first.connects("build");
    until("the first client to serve", || first.serves().then_some(()));
    first.a_session_ends();
    assert_eq!(palette(), ["build"]);
    fs::write("first-link", first.link_to("build")).unwrap();

    olo_kit::close_all_and_quit();
    closes.recv_timeout(GUARD).expect("the window wasn't asked");
    assert_eq!(open_the_other(), Some(REFUSED), "a window refused to close, so the first client still runs");
    assert!(first.serves() && is_connected("id:build").is_some(), "the second client took something from the first");

    olo_kit::quit();
    until("the first client to quit", || (!instance::running(ui::APP_ID)).then_some(()));
    assert_eq!(open_the_other(), Some(0));
    until("the host to see this client leave", || build.try_recv().is_err_and(|e| e == tokio::sync::mpsc::error::TryRecvError::Disconnected).then_some(()));
    assert!(first.ended.try_recv().is_err(), "this process was to run on");
    olo_kit::end_linger_for_tests();
    first.ended.recv_timeout(GUARD).unwrap();
}

/// The other client of the test above, each time it is opened.
fn opens() {
    let Some(other) = Running::otalk("otalk") else { std::process::exit(REFUSED) };
    let _hosts = ["build", "lab"].map(|host| other.connects(host));
    until("this client to serve", || other.serves().then_some(()));
    other.a_session_ends();
    assert_eq!(palette(), ["build", "lab"]);
    let link = fs::read_to_string("first-link").unwrap();
    assert!(is_connected(&link).is_some(), "a link that the first client made leads nowhere now");
    // The supervisor goes by this name.
    let name = fs::read_to_string("/proc/self/comm").unwrap();
    assert_eq!(olo_protocol::performance::tier(name.trim()), Some(olo_protocol::performance::SHELL_NICE));
}

/// OTalk in another profile has a Rex client that runs beside the desktop's
/// own, and so does a personal app. Tracker asks the desktop's about every
/// file link.
#[test]
fn a_link_leads_to_the_client_of_another_profile_that_made_it() {
    let test = thread::current().name().unwrap().to_owned();
    let other = Invocation { marker: "OLO_REX_TEST_OTHER_PROFILE", test: &test, args: &["--exact", &test, "--nocapture"] };
    if other.is_child() {
        let other = Running::otalk("games").expect("another profile's client has to wait for the desktop's");
        let _host = other.connects("lab");
        fs::write("link", other.link_to("lab")).unwrap();
        let _ = std::io::stdin().read(&mut [0]);
        return;
    }
    if !own(|_| {}) {
        return;
    }
    let first = Running::standalone(|| ui::init_app(Settings::default()));
    until("the desktop's client to serve", || first.serves().then_some(()));
    let mut other = other.prepare(Command::new(std::env::current_exe().unwrap()).stdin(Stdio::piped())).spawn().unwrap();
    let link = until("the other client", || fs::read_to_string("link").ok().filter(|link| !link.is_empty()));
    until("the other client's host", || is_connected(&link));
    assert!(is_connected("id:lab").is_none(), "only a link of its own leads to the other client");
    assert!(first.serves(), "the other client took a name that the desktop's answers at");
    drop(other.stdin.take());
    assert!(other.wait().unwrap().success());
}

/// The OTalk client's Preferences window has an ID of its own. Its menu's
/// Preferences… opened the desktop's as a second one beside it, because the
/// kit takes that item, and its keys, before the client sees them.
#[test]
fn the_otalk_clients_preferences_item_opens_its_own_window() {
    use std::os::unix::fs::PermissionsExt as _;
    if !own(|_| {}) {
        return;
    }
    fs::create_dir("bin").unwrap();
    fs::write("bin/olo-preferences", "#!/bin/sh\nprintf '%s\\n' \"$@\" > said && mv said opened\n").unwrap();
    fs::set_permissions("bin/olo-preferences", fs::Permissions::from_mode(0o755)).unwrap();
    let client = Running::otalk("otalk").expect("no other client runs");
    until("this client to serve", || client.serves().then_some(()));
    olo_kit::app_menu::open_settings("rex");
    let said: Vec<String> = until("Preferences", || fs::read_to_string("opened").ok()).lines().map(str::to_owned).collect();
    let (whose, panel) = Profile::preferences_request(&said).unwrap();
    assert_ne!(whose, Profile::Desktop, "{said:?}");
    assert_eq!(panel, ["rex"]);
}

/// The desktop's settings, kept as app_server keeps them.
fn app_server() -> Arc<std::sync::Mutex<olo_protocol::Settings>> {
    let kept = Arc::new(std::sync::Mutex::new(olo_protocol::Settings::default()));
    let (listener, settings) = (Listener::bind(olo_protocol::socket_path().unwrap()).unwrap(), kept.clone());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, settings) = (stream.unwrap(), settings.clone());
            thread::spawn(move || {
                for line in BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok) {
                    let reply = match serde_json::from_str(&line) {
                        Ok(Request::GetSettings) => Reply::Settings { settings: settings.lock().unwrap().clone() },
                        Ok(Request::EditSettings { settings: edited, .. }) => {
                            *settings.lock().unwrap() = *edited;
                            Reply::Ok
                        }
                        _ => Reply::Ok,
                    };
                    if writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).is_err() {
                        break;
                    }
                }
            });
        }
    });
    kept
}

/// A person can upgrade from a release that kept Rex's hosts in Rex's own
/// file, and never open the standalone client again.
#[test]
fn the_otalk_client_alone_serves_the_desktop_and_keeps_an_older_releases_hosts() {
    let here = own(|cmd| {
        cmd.env("OLO_SOCKET", "app-server.sock");
    });
    if !here {
        return;
    }
    let desktop = app_server();
    let old = olo_xdg::config_dir().join("rex.json");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, r#"{"saved_hosts":[{"id":"h1","label":"Build","endpoint":"ssh://dev@build.example"}],"host_policies":{"h1":{"allow_open_url":true}}}"#).unwrap();

    let only = Running::otalk("otalk").unwrap();
    until("this client to serve", || only.serves().then_some(()));
    let hosts = files(json!({"op": "hosts"})).unwrap();
    assert_eq!(hosts["hosts"][0]["label"], "Build", "{hosts}");
    until("Build in Preferences", || desktop.lock().unwrap().rex.hosts.iter().any(|h| h.id == "h1" && h.grants.open_links).then_some(()));

    // The person removes it there. Nothing brings it back at the next start.
    store::flush();
    assert!(carry_over(RexSettings::default()).hosts.is_empty());
}
