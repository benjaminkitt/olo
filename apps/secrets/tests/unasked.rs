//! No answer to the password's prompt: what the notification says then,
//! on a private bus with a notification service and a prompter this test
//! plays by hand.

#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    collections::HashMap,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Mutex, mpsc},
    time::Duration,
};

use zbus::{
    Address,
    address::transport::{Transport, Unix, UnixSocket},
    blocking::{Connection, MessageIterator, Proxy, connection::Builder, fdo::DBusProxy},
    fdo::RequestNameFlags,
    names::WellKnownName,
    zvariant::OwnedValue,
};

/// Ends a broken test, and nothing else.
const HANG_GUARD: Duration = Duration::from_secs(75);
const SECRETS: &str = "org.olo.Secrets1";

/// A folder whose path a bus address can say as it is. zbus escapes any other
/// byte, and doesn't undo that when it reads the address. (`TMPDIR` may be any
/// path.)
fn folder(prefix: &str, limit: usize) -> tempfile::TempDir {
    let root = test_dir::root();
    if root.to_str().is_some_and(|r| r.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.*\\".contains(c))) {
        test_dir::with_limit(prefix, limit)
    } else {
        test_dir::create(Path::new("/var/tmp"), prefix, 6)
    }
}

struct Notifications {
    bodies: Mutex<mpsc::Sender<String>>,
    early_unlock: Option<std::path::PathBuf>,
    owner: Mutex<Option<String>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app: String,
        _replaces: u32,
        _icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _timeout: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> u32 {
        *self.owner.lock().unwrap() = Some(header.sender().unwrap().to_string());
        if let Some(key) = &self.early_unlock {
            std::fs::write(key, [7u8; 32]).unwrap();
            Self::action_invoked(&emitter, 1, "unlock").await.unwrap();
            // Model a notification whose reply is delayed after the click.
            smol::Timer::after(Duration::from_millis(100)).await;
        }
        let unlock = actions.chunks_exact(2).find(|pair| pair[0] == "unlock").map_or("", |pair| pair[1].as_str());
        let _ = self.bodies.lock().unwrap().send(format!("{summary}\n{body}\n{unlock}"));
        1
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &zbus::object_server::SignalEmitter<'_>, id: u32, key: &str) -> zbus::Result<()>;

    fn close_notification(&self, id: u32, #[zbus(header)] header: zbus::message::Header<'_>) {
        let owner = self.owner.lock().unwrap().take();
        let action = if owner.as_deref() == Some(header.sender().unwrap().as_str()) { "closed" } else { "not the owner of" };
        let _ = self.bodies.lock().unwrap().send(format!("{action} {id}"));
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Why it's locked, as Olo Doctor reads it: written by the time an
/// `Unlock` is answered.
fn status(run: &Path) -> String {
    let text = std::fs::read(run.join("olo-secrets.json")).unwrap();
    serde_json::from_slice::<serde_json::Value>(&text).unwrap()["error"].as_str().unwrap().to_owned()
}

#[test]
fn a_prompt_that_can_t_be_shown_is_said_in_plain_words() {
    let dir = folder("unasked-", 90);
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let address = Address::new(Transport::Unix(Unix::new(UnixSocket::File(dir.path().join("bus"))))).to_string();
    let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
    std::thread::spawn(move || zbus::block_on(bus.run()));
    let connect = || Builder::address(address.as_str()).unwrap().method_timeout(HANG_GUARD);
    let (tx, bodies) = mpsc::channel();
    let _notifications = connect()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at("/org/freedesktop/Notifications", Notifications { bodies: Mutex::new(tx), early_unlock: None, owner: Mutex::default() })
        .unwrap()
        .build()
        .unwrap();
    let conn: Connection = connect().build().unwrap();

    // A new session keyring: no key of this account's is found or left.
    // SAFETY: KEYCTL_JOIN_SESSION_KEYRING with no name.
    assert!(unsafe { libc::syscall(libc::SYS_keyctl, 1 as libc::c_long, std::ptr::null::<libc::c_char>()) } > 0);
    let _secrets = Running(
        Command::new(env!("CARGO_BIN_EXE_olo-secrets"))
            .env_clear()
            .env("HOME", dir.path())
            .env("OLO_LANGUAGE", "de")
            .env("OLO_DATA", olo_xdg::data_dirs().iter().find(|d| d.join("words/de.txt").is_file()).expect("the German catalog"))
            .env("XDG_RUNTIME_DIR", &run)
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .env("OLO_SECRETS_SERVE", "1")
            .env("OLO_SECRETS_STORE", dir.path().join("secrets.store"))
            .env("OLO_SECRETS_TEST_PASSWORD", "never typed")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let body = || bodies.recv_timeout(HANG_GUARD).expect("no notification");

    // The agent isn't running: typing the password can't help yet.
    assert_eq!(
        body(),
        "Die Geheimnisse der Programme sind gesperrt\nOlo kann nicht nach Ihrem Anmeldepasswort fragen, weil die Authentifizierung nicht läuft. Starten Sie sie unter Einstellungen ▸ Dienste.\nEntsperren …"
    );
    let secrets = Proxy::new(&conn, SECRETS, "/org/olo/Secrets1", SECRETS).unwrap();
    assert!(!secrets.call::<_, _, bool>("Unlock", &(false,)).unwrap());
    assert_eq!(status(&run), "Olo can’t ask for your login password because Authentication isn’t running. Start it in Preferences ▸ Services");

    // It dies with the prompt: Unlock brings another.
    let prompter = connect().build().unwrap();
    let mut calls = MessageIterator::from(&prompter);
    DBusProxy::new(&prompter).unwrap().request_name(WellKnownName::try_from("org.gnome.keyring.SystemPrompter").unwrap(), RequestNameFlags::DoNotQueue.into()).unwrap();
    let (tx, died) = mpsc::channel();
    std::thread::spawn(move || {
        let begun = calls.by_ref().map_while(Result::ok).find(|m| m.header().member().is_some_and(|m| m == "BeginPrompting")).unwrap();
        prompter.reply(&begun.header(), &()).unwrap();
        prompter.close().unwrap();
        tx.send(()).unwrap();
    });
    assert!(!secrets.call::<_, _, bool>("Unlock", &(true,)).unwrap());
    died.recv_timeout(HANG_GUARD).expect("the prompter wasn't asked");
    assert_eq!(
        body(),
        "Die Geheimnisse der Programme sind gesperrt\nProgramme können erst auf ihre Zugangsdaten, Schlüssel und WLAN-Passwörter zugreifen, wenn Sie sie mit Ihrem Anmeldepasswort entsperren.\nEntsperren …"
    );
    assert!(!secrets.call::<_, _, bool>("Unlock", &(false,)).unwrap());
    assert_eq!(status(&run), "the secrets stay locked: the login password wasn't given");
}

fn locked_store(early_unlock: bool, remove_program: bool, check: impl FnOnce(&Path, &Running, mpsc::Receiver<String>)) {
    let dir = folder("locked-", 90);
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let address = format!("unix:path={}", dir.path().join("bus").display());
    let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
    std::thread::spawn(move || zbus::block_on(bus.run()));
    let key = dir.path().join("key");
    std::fs::write(&key, b"incomplete").unwrap();
    let (tx, notes) = mpsc::channel();
    let _notifications = Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at("/org/freedesktop/Notifications", Notifications { bodies: Mutex::new(tx), early_unlock: early_unlock.then(|| key.clone()), owner: Mutex::default() })
        .unwrap()
        .build()
        .unwrap();
    let private = dir.path().join("olo-secrets");
    let program = Path::new(env!("CARGO_BIN_EXE_olo-secrets"));
    if remove_program {
        std::fs::copy(program, &private).unwrap();
    }
    let secrets = Running(
        Command::new(if remove_program { &private } else { program })
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", &run)
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .env("OLO_SECRETS_SERVE", "1")
            .env("OLO_SECRETS_STORE", dir.path().join("secrets.store"))
            .env("OLO_SECRETS_KEYFILE", key)
            .env("OLO_SECRETS_TEST_PASSWORD", "never typed")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    if remove_program {
        std::fs::remove_file(private).unwrap();
    }
    check(dir.path(), &secrets, notes);
}

#[test]
fn unlock_clicked_before_notify_returns_retries_the_locked_store() {
    locked_store(true, false, |dir, _, notes| {
        // The key file is complete only when the notification is shown.
        let notice = notes.recv_timeout(Duration::from_secs(10)).expect("no locked notice");
        assert_eq!(notice, "Programs’ secrets are locked\nOlo couldn’t open the keyring. See Preferences ▸ Security ▸ Codes &amp; Secrets for details.\nUnlock…");
        assert_eq!(notes.recv_timeout(Duration::from_secs(5)).as_deref(), Ok("closed 1"), "Unlock was lost");
        assert!(dir.join("secrets.store").is_file());
    });
}

#[test]
fn the_locked_notice_is_withdrawn_by_its_sender_before_an_upgrade() {
    for missing in [false, true] {
        locked_store(false, missing, |_, secrets, notes| {
            let next = || notes.recv_timeout(HANG_GUARD).expect("no notification");
            let locked = next();
            // SAFETY: the test's child is still held and cannot have been reaped.
            assert_eq!(unsafe { libc::kill(secrets.0.id() as i32, libc::SIGURG) }, 0);
            assert_eq!(next(), "closed 1", "the old Unlock button survived the upgrade");
            assert_eq!(next(), locked, "the locked store lost its Unlock button (missing program = {missing})");
        });
    }
}
