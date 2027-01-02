//! The desktop's two clients as a person has them: a process each, with
//! hosts, sockets and locks of its own, on one desktop.

use std::{
    collections::HashMap,
    fs,
    io::{BufRead as _, BufReader, Write as _},
    os::unix::net::{UnixListener as Listener, UnixStream as Stream},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use olo_kit::{Cx, Element, IntoElement, View, WindowOptions, div, lint, store};
use olo_protocol::{Reply, Request};
use olo_rex_client::{SessionSummary, ssh::Verified};
use olo_rex_manage::serving::Serving;
use serde_json::{Value, json};
use test_invocation::Invocation;
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

use super::*;
use crate::hub::{HostRuntime, desktop};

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

/// This process, as one of the two clients.
struct Running {
    hub: Arc<RexHub>,
    client: Client,
    rt: tokio::runtime::Runtime,
    ended: mpsc::Receiver<()>,
}

impl Running {
    fn start(client: Client, starts: impl FnOnce() + Send + 'static) -> Self {
        let ended = lint::program_that_ends(move |_| starts());
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        Self { hub: ui::app_hub().expect("the client didn't start"), client, rt, ended }
    }

    fn otalk() -> Self {
        let rex = HostedRex::prepare(&olo_xdg::data_dir().join("otalk/rex/terminal")).unwrap();
        Self::start(Client::Otalk, move || rex.start(&mut Vec::new()))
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
        serving::current() == Some(Serving { client: self.client, pid })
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

/// The client and the host of each row that the palette has.
fn palette() -> Vec<String> {
    let rows: Vec<Value> = serde_json::from_slice(&fs::read(olo_xdg::state_dir().join("rex/palette-index.json")).unwrap()).unwrap();
    rows.iter().map(|row| format!("{} {}", row["client"].as_str().unwrap(), row["host_key"].as_str().unwrap())).collect()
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

/// What a person copies in a client can be pasted after they quit it, as
/// the process runs on. The other client can't wait for that.
#[test]
fn the_client_that_waits_serves_the_desktop_once_the_other_one_has_quit() {
    let test = thread::current().name().unwrap().to_owned();
    let second = Invocation { marker: "OLO_REX_TEST_SECOND_CLIENT", test: &test, args: &["--exact", &test, "--nocapture"] };
    if second.is_child() {
        return waits_and_takes_over();
    }
    if !own(|_| {}) {
        return;
    }
    olo_kit::linger_for_tests();
    let (asked, closes) = mpsc::channel();
    let first = Running::start(Client::Standalone, move || {
        starts(false);
        ui::init_app(Settings::default());
        olo_kit::open_window(WindowOptions::new("Olo Rex", 300., 200.), |_| Draft(asked));
    });
    let mut build = first.connects("build");
    until("the first client to serve", || first.serves().then_some(()));
    first.a_session_ends();
    assert_eq!(palette(), ["standalone build"]);
    fs::write("first-link", first.link_to("build")).unwrap();

    // (It finds this desktop in the environment.)
    let mut second = second.prepare(&mut Command::new(std::env::current_exe().unwrap())).spawn().unwrap();
    // Tracker asks the client that serves, also for a host that only the
    // other one is connected to.
    let link = until("the second client", || fs::read_to_string("second-link").ok().filter(|link| !link.is_empty()));
    for host in ["id:lab", &link] {
        until("the second client's host", || is_connected(host));
    }
    assert!(first.serves(), "the second client took a name that the first one answers at");

    olo_kit::close_all_and_quit();
    closes.recv_timeout(GUARD).expect("the window wasn't asked");
    assert!(first.serves() && is_connected("id:build").is_some(), "a window refused to close, so the client still runs");

    olo_kit::quit();
    until("the host to see this client leave", || build.try_recv().is_err_and(|e| e == tokio::sync::mpsc::error::TryRecvError::Disconnected).then_some(()));
    assert!(second.wait().unwrap().success(), "the second client didn't take over");
    assert!(first.ended.try_recv().is_err(), "this process was to run on");
    olo_kit::end_linger_for_tests();
    first.ended.recv_timeout(GUARD).unwrap();
}

/// The second client of the test above.
fn waits_and_takes_over() {
    let second = Running::otalk();
    let _hosts = ["build", "lab"].map(|host| second.connects(host));
    second.a_session_ends();
    assert_eq!(palette(), ["standalone build"], "the client that waits wrote the palette's index");
    fs::write("second-link", second.link_to("lab")).unwrap();

    until("this client to take over", || second.serves().then_some(()));
    assert_eq!(palette(), ["otalk build", "otalk lab"]);
    let link = fs::read_to_string("first-link").unwrap();
    assert!(is_connected(&link).is_some(), "a link that the first client made leads nowhere now");
    // The supervisor goes by this name.
    let name = fs::read_to_string("/proc/self/comm").unwrap();
    assert_eq!(olo_protocol::performance::tier(name.trim()), Some(olo_protocol::performance::SHELL_NICE));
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

    let only = Running::otalk();
    until("this client to serve", || only.serves().then_some(()));
    let hosts = files(json!({"op": "hosts"})).unwrap();
    assert_eq!(hosts["hosts"][0]["label"], "Build", "{hosts}");
    until("Build in Preferences", || desktop.lock().unwrap().rex.hosts.iter().any(|h| h.id == "h1" && h.grants.open_links).then_some(()));

    // The person removes it there. Nothing brings it back at the next start.
    store::flush();
    assert!(carry_over(RexSettings::default()).hosts.is_empty());
}
