//! What this client tells a host of the desktop it is on. The app's own
//! connection tells it to a private server, and the tests read it there with
//! the rule a host uses (`olo_rex_client::desktop`).
use std::{
    path::PathBuf,
    process::Command,
    sync::{Arc, Once, Weak},
    time::Duration,
};

use olo_rex_client::{
    ControlClient, ControlEvent, RexEndpoint,
    desktop::{ENTRY, choose},
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};

use crate::hub::{RexHub, desktop::declared};

#[path = "../../../../../crates/rex/tests/scratch/mod.rs"]
mod scratch;

/// Runs `test` again in a process with folders of its own, and says what it
/// printed. None: this is that process. Whether a client serves belongs to
/// the process, so no other test may be in it.
fn own(test: &str, setup: fn(&mut Command)) -> Option<String> {
    let home = crate::test_dir::with_limit("rex-desktop-", 60);
    olo_kit::lint::own_program_with(test, |cmd| {
        cmd.env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin").env("OLO_HEADLESS", "1").env("WAYLAND_DISPLAY", "wayland-1");
        for name in ["LD_LIBRARY_PATH", "OLO_REX_TEST_BIN"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        for name in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            cmd.env(name, home.path());
        }
        setup(cmd);
    })
}

#[test]
fn a_host_asks_this_client_for_as_long_as_it_serves_the_desktop() {
    if own("hub::tests::desktop::a_host_asks_this_client_for_as_long_as_it_serves_the_desktop", |_| {}).is_some() {
        return;
    }
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(serves(&hub));
}

async fn serves(hub: &Arc<RexHub>) {
    let Some(server) = scratch::Scratch::start().await.unwrap() else { return };
    let waiting = declared(31);
    let sock = server.dir.join("link.sock");
    tokio::spawn(link(UnixListener::bind(&sock).unwrap(), server.sock.clone(), Arc::downgrade(hub)));
    hub.add_host_as("work".into(), "Work".into(), format!("unix://{}", sock.display()), false, false, true);
    let connected = async {
        loop {
            let control = hub.state.lock().unwrap().hosts["work"].control.clone();
            if let Some(control) = control {
                break control;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    let this = timeout(Duration::from_secs(20), connected).await.expect("the host wasn't connected");

    // Another client of the desktop connects last. A host asks that one
    // whenever it hasn't heard that this one serves.
    let (other, _events) = server.connect().await.unwrap();
    other.client_keymap(&waiting, &[], &[]).await.unwrap();
    let asked = async || {
        let mut seen = Vec::new();
        for client in [&this, &other] {
            let id = json!({"client_id":client.client_id()});
            seen.push(other.call_raw("client.inspect", Some(id)).await.unwrap().payload);
        }
        choose(&seen).map(str::to_owned)
    };
    let comes_to = async |what: &str, client: &ControlClient| {
        let told = async {
            while asked().await.as_deref() != client.client_id() {
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(Duration::from_secs(10), told).await.unwrap_or_else(|_| panic!("the host wasn't told: {what}"));
    };
    comes_to("this client began to serve while it was connecting", &this).await;

    // Both of these declare the client's commands again.
    let endpoint = RexEndpoint::Unix(sock);
    let changed = ControlEvent::KeymapChanged { generation: 0, hash: String::new() };
    hub.inner.handle_control_event("work", &this, &endpoint, 0, changed).await;
    assert_eq!(asked().await.as_deref(), this.client_id(), "after the host's configuration changed");
    hub.inner.refresh_host("work", &this, &endpoint).await.unwrap();
    assert_eq!(asked().await.as_deref(), this.client_id(), "after some of the host's events were missed");

    hub.serve_desktop(false);
    comes_to("this client no longer serves", &other).await;
    // The thread that takes the desktop's names is outside the hub's runtime.
    std::thread::scope(|threads| threads.spawn(|| hub.serve_desktop(true)).join()).unwrap();
    comes_to("this client serves again", &this).await;
}

/// Carries the app's connections to the server. This client begins to
/// serve as its catalog first goes by. That is the one long message among
/// the first, and the host isn't connected until it is answered.
async fn link(listener: UnixListener, server: PathBuf, hub: Weak<RexHub>) {
    static BEGINS: Once = Once::new();
    while let Ok((app, _)) = listener.accept().await {
        let (backend, hub) = (UnixStream::connect(&server).await.unwrap(), hub.clone());
        tokio::spawn(async move {
            let (mut from_app, mut to_app) = app.into_split();
            let (mut from_server, mut to_server) = backend.into_split();
            let sends = async {
                let (mut buf, mut sent) = ([0; 4096], 0);
                while let Ok(n @ 1..) = from_app.read(&mut buf).await {
                    sent += n;
                    if sent > 16 * 1024 {
                        BEGINS.call_once(|| hub.upgrade().unwrap().serve_desktop(true));
                    }
                    if to_server.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                let _ = to_server.shutdown().await;
            };
            let _ = tokio::join!(sends, tokio::io::copy(&mut from_server, &mut to_app));
        });
    }
}

const NAMES: &str = "hub::tests::desktop::both_clients_name_the_same_desktop_and_an_agent_screen_names_its_own";
const OTALK: &str = "OLO_TEST_AS_OTALK";

/// The desktop that a client in a process of its own says it is of.
fn named(setup: fn(&mut Command)) -> Option<String> {
    let log = own(NAMES, setup)?;
    Some(log.split_whitespace().find(|word| word.starts_with("desktop:")).expect("the client named no desktop").to_owned())
}

#[test]
fn both_clients_name_the_same_desktop_and_an_agent_screen_names_its_own() {
    let Some(app) = named(|_| {}) else {
        let profile = PathBuf::from(std::env::var_os("HOME").unwrap()).join("terminal");
        let _otalk = std::env::var_os(OTALK).map(|_| crate::HostedRex::prepare(&profile).unwrap());
        let entry = declared(31).into_iter().find(|action| action.name == ENTRY).unwrap();
        println!("\n{}", entry.keywords.unwrap());
        return;
    };
    let otalk = named(|cmd| {
        cmd.env(OTALK, "1");
    });
    let screen = named(|cmd| {
        cmd.env("WAYLAND_DISPLAY", "wayland-7");
    });
    assert_eq!(otalk.as_ref(), Some(&app), "a host would refuse to choose between the desktop's own clients");
    assert_ne!(screen.as_ref(), Some(&app), "a request could go to a screen nobody is looking at");
}
