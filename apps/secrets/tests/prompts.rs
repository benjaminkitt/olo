//! A prompt its asker dismissed (it gave up waiting) is over: the password
//! given to it after opens nothing and says nothing more (Astra's review,
//! 2026-11-28, #19: it unlocked the collection, and said `Completed` a
//! second time to an asker long gone). On a private bus with olo-secrets
//! serving from a key file and this test's own prompter.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    collections::BTreeMap,
    ffi::OsString,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_system::keyring_prompt::{Answer, Event, Prompter};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const PASSWORD: &str = "fixture password";
const BUS: &str = "unix:path=bus";

/// End the children before their folder goes, even on a panic.
struct Started {
    child: Child,
    group: bool,
}

impl Drop for Started {
    fn drop(&mut self) {
        if self.group && matches!(self.child.try_wait(), Ok(None)) {
            // SAFETY: our unreaped child leads its own process group.
            // A stalled test may have started olo-secrets there too.
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run the prompter and its clients in a private working directory. The
/// relative bus address fits even when TMPDIR is too long for a socket.
fn private_home() -> Option<PathBuf> {
    let args = ["--exact", "a_dismissed_prompt_answered_after_opens_nothing", "--nocapture"];
    let environment = |dir: &Path, parent: u32| -> BTreeMap<OsString, OsString> {
        BTreeMap::from([
            ("PROMPT_TEST_PARENT".into(), parent.to_string().into()),
            ("HOME".into(), dir.as_os_str().to_owned()),
            ("TMPDIR".into(), dir.as_os_str().to_owned()),
            ("XDG_RUNTIME_DIR".into(), dir.join("run").into_os_string()),
            ("DBUS_SESSION_BUS_ADDRESS".into(), BUS.into()),
            ("DBUS_SYSTEM_BUS_ADDRESS".into(), "unix:path=absent".into()),
        ])
    };
    // SAFETY: getppid takes no arguments.
    let parent = unsafe { libc::getppid() } as u32;
    if std::env::var("PROMPT_TEST_PARENT").ok() == Some(parent.to_string()) && std::env::args_os().skip(1).collect::<Vec<_>>() == args {
        let dir = std::env::current_dir().unwrap();
        assert!(std::env::vars_os().collect::<BTreeMap<_, _>>() == environment(&dir, parent), "unexpected prompt child environment");
        return Some(dir);
    }
    let folder = test_dir::new("olo-prompts-");
    let dir = folder.path().canonicalize().unwrap();
    std::fs::create_dir(dir.join("run")).unwrap();
    let child = Command::new(std::env::current_exe().unwrap()).args(args).current_dir(&dir).process_group(0).env_clear().envs(environment(&dir, std::process::id())).spawn().unwrap();
    let mut test = Started { child, group: true };
    let start = Instant::now();
    let status = loop {
        if let Some(status) = test.child.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(90), "the private prompt child stalled");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success() && dir.join("finished").is_file(), "the private prompt test did not finish");
    drop(folder);
    assert!(!dir.exists());
    None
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

#[test]
fn a_dismissed_prompt_answered_after_opens_nothing() {
    let Some(dir) = private_home() else { return };
    let mut daemon = zbus::block_on(olo_bus::bus::Bus::for_address(Some(BUS))).unwrap();
    std::thread::spawn(move || zbus::block_on(daemon.run()));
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
        .env_clear()
        .env("HOME", &dir)
        .env("TMPDIR", &dir)
        .env("DBUS_SESSION_BUS_ADDRESS", BUS)
        .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=absent")
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("OLO_SECRETS_SERVE", "1")
        .env("OLO_SECRETS_STORE", dir.join("secrets.store"))
        .env("OLO_SECRETS_KEYFILE", dir.join("keyfile"))
        .env("OLO_SECRETS_TEST_PASSWORD", PASSWORD)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Started { child: olo, group: false };
    let serving = || std::fs::read_to_string(dir.join("run/olo-secrets.json")).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).is_some_and(|v| v["serving"] == true);
    wait_for("olo-secrets serving", serving);
    let connect = || zbus::blocking::connection::Builder::address(BUS).unwrap().method_timeout(Duration::from_secs(10)).build().unwrap();
    let conn = connect();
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
    // Nothing should have to answer the dismissed window to close it.
    let dismissed = closed.recv_timeout(Duration::from_secs(5));
    prompter.answer(id, Answer::Password(PASSWORD.into()), false);
    assert_eq!(dismissed, Ok(id), "the dismissed window waited for an answer");
    assert!(said.recv_timeout(Duration::from_millis(500)).is_err(), "a dismissed prompt said Completed again");
    let (opened, again): (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Unlock", &(vec![&collection],)).unwrap();
    assert!(opened.is_empty() && again.as_str() != "/", "the password given to a dismissed prompt opened the collection");
    // A second caller leaves instead of dismissing its prompt.
    let other = connect();
    let service = zbus::blocking::Proxy::new(&other, "org.freedesktop.secrets", "/org/freedesktop/secrets", "org.freedesktop.Secret.Service").unwrap();
    let (_, path): (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Unlock", &(vec![&collection],)).unwrap();
    let prompt = zbus::blocking::Proxy::new(&other, "org.freedesktop.secrets", path.as_str(), "org.freedesktop.Secret.Prompt").unwrap();
    prompt.call::<_, _, ()>("Prompt", &("",)).unwrap();
    let id = shown.recv_timeout(Duration::from_secs(5)).expect("the second caller's prompt");
    // An upgrade waits while the window is open. When the caller leaves,
    // the worker must finish so Secrets can reclaim its bus name after exec.
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
    let owner = || dbus.get_name_owner("org.freedesktop.secrets".try_into().unwrap()).ok();
    let before = owner().unwrap();
    let pid = started.child.id();
    let marker = olo_kit_base::restore::waiting_marker(pid);
    // SAFETY: this test owns the child and hasn't reaped it.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGURG) }, 0);
    wait_for("the upgrade to wait for the prompt", || marker.is_file());
    other.close().unwrap();
    assert_eq!(closed.recv_timeout(Duration::from_secs(5)), Ok(id), "the caller left its password window open");
    wait_for("the upgrade to finish after disconnect", || !marker.exists() && owner().is_some_and(|now| now != before) && serving());
    drop(prompter);
    drop(started);
    std::fs::write(dir.join("finished"), []).unwrap();
}
