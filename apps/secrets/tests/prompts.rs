//! A prompt its asker dismissed (it gave up waiting) is over: the password
//! given to it after opens nothing and says nothing more (Astra's review,
//! 2026-11-28, #19: it unlocked the collection, and said `Completed` a
//! second time to an asker long gone). On a private bus with olo-secrets
//! serving from a key file and this test's own prompter.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_system::keyring_prompt::{Answer, Event, Prompter};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const PASSWORD: &str = "fixture password";

/// End the children before their folder goes, even on a panic.
struct Started(Vec<std::process::Child>);

impl Drop for Started {
    fn drop(&mut self) {
        for c in self.0.iter_mut().rev() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// `ready`, looked at until it is (15 s at most): what's started has no
/// signal of its own to wait on (a socket made, a status written).
fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(15), "waited 15 s for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[ignore = "live: secrets, a private bus daemon"]
#[test]
fn a_dismissed_prompt_answered_after_opens_nothing() {
    let folder = test_dir::new("bus-");
    let dir = folder.path().to_owned();
    std::fs::create_dir_all(dir.join("run")).unwrap();
    std::fs::write(
        dir.join("bus.conf"),
        format!(
            "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n<busconfig><type>session</type><listen>unix:path={}/bus</listen><policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>\n",
            dir.display()
        ),
    )
    .unwrap();
    // (No bus to run on: said, never passed by; skipped only where that's
    // asked for, and said so. Astra's second review, 2026-11-28, #49.)
    let daemon = match Command::new("dbus-daemon").arg(format!("--config-file={}", dir.join("bus.conf").display())).arg("--nofork").stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(d) => d,
        Err(e) => {
            // (A machine without dbus-daemon can't run a private bus of its
            // own: said, and passed over — TODO #41 has one provided where
            // the suite runs. It used to fail the suite here, which made a
            // missing tool look like a broken Olo.)
            eprintln!("skipped: no dbus-daemon to run a private bus on ({e}; TODO #41)");
            return;
        }
    };
    let mut started = Started(vec![daemon]);
    wait_for("the bus", || dir.join("bus").exists());
    let bus = format!("unix:path={}/bus", dir.display());
    // (This test's prompter is on that bus: the only test in this
    // program, so nothing else reads the variable.)
    // SAFETY: set before any thread of this test uses the environment.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus) };
    let (shown_tx, shown) = mpsc::channel();
    let (closed_tx, closed) = mpsc::channel();
    let prompter = Prompter::serve(move |e| match e {
        Event::Show { id, .. } => {
            let _ = shown_tx.send(id);
        }
        Event::Close(id) => {
            let _ = closed_tx.send(id);
        }
    })
    .unwrap();
    std::fs::write(dir.join("keyfile"), b"0123456789abcdef0123456789abcdef").unwrap();
    let olo = Command::new(env!("CARGO_BIN_EXE_olo-secrets"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("OLO_SECRETS_SERVE", "1")
        .env("OLO_SECRETS_STORE", dir.join("secrets.store"))
        .env("OLO_SECRETS_KEYFILE", dir.join("keyfile"))
        .env("OLO_SECRETS_TEST_PASSWORD", PASSWORD)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("OLO_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    started.0.push(olo);
    let serving = || std::fs::read_to_string(dir.join("run/olo-secrets.json")).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).is_some_and(|v| v["serving"] == true);
    wait_for("olo-secrets serving", serving);
    let conn = zbus::blocking::connection::Builder::address(bus.as_str()).unwrap().build().unwrap();
    let service = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", "/org/freedesktop/secrets", "org.freedesktop.Secret.Service").unwrap();
    let collection: OwnedObjectPath = service.call("ReadAlias", &("default",)).unwrap();
    assert_ne!(collection.as_str(), "/", "no default collection");
    let _: (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Lock", &(vec![&collection],)).unwrap();
    // Asked to open it: a prompt, shown.
    let (opened, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Unlock", &(vec![&collection],)).unwrap();
    assert!(opened.is_empty() && prompt.as_str() != "/", "a locked collection opened unasked");
    let p = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", prompt.as_str(), "org.freedesktop.Secret.Prompt").unwrap();
    let completed = p.receive_signal("Completed").unwrap();
    let (said_tx, said) = mpsc::channel();
    std::thread::spawn(move || {
        for m in completed {
            let (dismissed, _): (bool, OwnedValue) = m.body().deserialize().unwrap();
            if said_tx.send(dismissed).is_err() {
                return;
            }
        }
    });
    p.call::<_, _, ()>("Prompt", &("",)).unwrap();
    let id = shown.recv_timeout(Duration::from_secs(15)).expect("the password wasn't asked for");
    // Its asker gives up: dismissed, said once.
    p.call::<_, _, ()>("Dismiss", &()).unwrap();
    assert_eq!(said.recv_timeout(Duration::from_secs(10)), Ok(true), "not said dismissed");
    // The person types the password after: nothing opened, nothing more said.
    prompter.answer(id, Answer::Password(PASSWORD.into()), false);
    // (Its password taken by the worker, its window closed: what it would do
    // with it is done by then, never assumed after a silence; Astra's second
    // review, #48. Then no second `Completed`, and the collection, asked of
    // again, still locked, a prompt of its own.)
    assert_eq!(closed.recv_timeout(Duration::from_secs(15)), Ok(id), "the answered prompt's window never closed");
    assert!(said.recv_timeout(Duration::from_millis(500)).is_err(), "a dismissed prompt said Completed again");
    let (opened, again): (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Unlock", &(vec![&collection],)).unwrap();
    assert!(opened.is_empty() && again.as_str() != "/", "the password given to a dismissed prompt opened the collection");
    drop(prompter);
    drop(started);
    drop(folder);
    assert!(!dir.exists());
}
