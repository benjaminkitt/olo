//! olo-secrets taking over from a real GNOME Keyring that something else
//! started: its items (two keyrings of the one password) read from its
//! files natively with the password asked once, GNOME Keyring asked to
//! quit, the name taken; then libsecret's own client (`secret-tool`, an
//! encrypted session as Chrome's) asking; started again, nothing asked;
//! a program asking while olo-secrets is away waiting for it
//! (`--activated`), GNOME Keyring never started. Nothing is handed back
//! to GNOME Keyring: Olo needs nothing of GNOME's. Needs a private bus
//! with its own GNOME Keyring (login keyring unlocked with "test"), never
//! the session's:
//!
//!   eval "$(tools/dev/private-keyring start | grep ^export)"
//!   KEYRING_TEST_BUS=$DBUS_SESSION_BUS_ADDRESS cargo test -p olo-secrets --test takeover -- --ignored --nocapture
//!   tools/dev/private-keyring stop

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::{BufRead as _, BufReader, Write as _},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use olo_system::keyring_prompt::{Answer, Event, Prompter};

/// Prompts answered.
static PROMPTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The private keyring's directory (tools/dev/private-keyring's).
const DIR: &str = "/var/tmp/olo-dev/keyring";

fn tool(bus: &str, args: &[&str], input: Option<&str>) -> (bool, String) {
    let mut c = Command::new("secret-tool");
    c.args(args)
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", bus)
        .env("HOME", format!("{DIR}/home"))
        .env("XDG_RUNTIME_DIR", format!("{DIR}/run"))
        .env("PATH", "/usr/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().expect("secret-tool");
    if let Some(i) = input {
        child.stdin.take().unwrap().write_all(i.as_bytes()).unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

/// The private GNOME Keyring's daemons (by their environment).
fn keyring_daemons() -> Vec<u32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if !comm.starts_with("gnome-keyring") {
            continue;
        }
        let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        if env.split(|b| *b == 0).any(|kv| kv == format!("XDG_RUNTIME_DIR={DIR}/run").as_bytes()) {
            out.push(pid);
        }
    }
    out
}

struct Secrets {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Secrets {
    fn start(bus: &str, scratch: &std::path::Path) -> Secrets {
        Secrets::start_with(bus, scratch, &[])
    }

    fn start_with(bus: &str, scratch: &std::path::Path, env: &[(&str, String)]) -> Secrets {
        let mut child = Command::new(env!("CARGO_BIN_EXE_olo-secrets"))
            .env_clear()
            .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
            .env("DBUS_SESSION_BUS_ADDRESS", bus)
            .env("HOME", format!("{DIR}/home"))
            .env("XDG_RUNTIME_DIR", format!("{DIR}/run"))
            .env("XDG_CONFIG_HOME", scratch.join("config"))
            .env("OLO_SECRETS_SERVE", "1")
            .env("OLO_SECRETS_TEST_PASSWORD", "test")
            .env("OLO_SECRETS_STORE", scratch.join("secrets.store"))
            .env("RUST_LOG", "olo_secrets=debug,info")
            .stderr(Stdio::piped())
            .spawn()
            .expect("olo-secrets");
        let err = child.stderr.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(err).lines().map_while(Result::ok) {
                eprintln!("  olo-secrets: {l}");
                let _ = tx.send(l);
            }
        });
        Secrets { child, lines }
    }

    /// Wait for a line saying `what`.
    fn wait_for(&self, what: &str) -> String {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(l) if l.contains(what) => return l,
                Ok(l) if l.contains("WARN") => panic!("olo-secrets: {l}"),
                Ok(_) => {}
                Err(_) => panic!("olo-secrets never said “{what}”"),
            }
        }
    }
}

impl Drop for Secrets {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn join_new_session_keyring() {
    // SAFETY: KEYCTL_JOIN_SESSION_KEYRING with no name: a new anonymous one
    // (what olo-secrets keeps for the login never reaches the person's).
    assert!(unsafe { libc::syscall(libc::SYS_keyctl, 1 as libc::c_long, std::ptr::null::<libc::c_char>()) } > 0);
}

#[ignore = "live: secrets, a private bus daemon"]
#[test]
#[ignore]
fn takes_over_from_a_running_gnome_keyring() {
    let bus = std::env::var("KEYRING_TEST_BUS").expect("KEYRING_TEST_BUS (see the top)");
    assert!(bus.contains("/olo-dev/"), "not a private test bus: {bus}");
    // SAFETY: set before any thread reads them.
    unsafe {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus);
        std::env::set_var("XDG_RUNTIME_DIR", format!("{DIR}/run"));
        std::env::remove_var("WAYLAND_DISPLAY");
    }
    join_new_session_keyring();
    let folder = test_dir::new("takeover-");
    let scratch = folder.path().to_owned();
    // A prompter answering "test" (the private keyrings' password, and
    // the test's stand-in for the account's).
    let (tx, rx) = mpsc::channel();
    let prompter = Arc::new(Prompter::serve(move |e| tx.send(e).unwrap()).unwrap());
    {
        let p = prompter.clone();
        std::thread::spawn(move || {
            for e in rx {
                if let Event::Show { id, .. } = e {
                    PROMPTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    eprintln!("  (prompt {id} answered)");
                    p.answer(id, Answer::Password("test".into()), false);
                }
            }
        });
    }

    // Items in GNOME Keyring first, as Chrome and a program of Olo's put
    // them, and in a second keyring of the same password (as a client
    // once made beside `login`).
    assert!(tool(&bus, &["store", "--label=Chrome Safe Storage", "application", "chrome"], Some("chrome-key")).0);
    assert!(tool(&bus, &["store", "--label=Old", "application", "olo-test", "kind", "old"], Some("old-value")).0);
    let second = make_keyring(&bus, "Login");
    store_in(&bus, &second, "Second", &[("application", "olo-test"), ("kind", "second")], b"second-value");
    assert_eq!(keyring_daemons().len(), 1, "one private GNOME Keyring");

    // Taken over: the password asked once (a new store, no key from PAM),
    // GNOME Keyring's three read from its files, it asked to quit.
    // (GNOME Keyring asked for the second keyring's password as it made it.)
    let before = PROMPTS.load(std::sync::atomic::Ordering::SeqCst);
    let s = Secrets::start(&bus, &scratch);
    let said = s.wait_for("answering for the keyring");
    assert!(said.contains("3 copied"), "{said}");
    assert_eq!(PROMPTS.load(std::sync::atomic::Ordering::SeqCst), before + 1, "asked once");
    assert!(scratch.join("secrets.login").exists(), "sealed by the password");
    let end = Instant::now() + Duration::from_secs(5);
    while !keyring_daemons().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(keyring_daemons().is_empty(), "GNOME Keyring quit");
    assert_eq!(tool(&bus, &["lookup", "application", "olo-test", "kind", "second"], None).1, "second-value");

    // libsecret's encrypted sessions, many times (a shared secret with a
    // zero first byte comes about once in 256).
    let t = Instant::now();
    for _ in 0..300 {
        let (ok, out) = tool(&bus, &["lookup", "application", "chrome"], None);
        assert!(ok && out == "chrome-key", "lookup: {out}");
    }
    eprintln!("300 lookups in {:?}", t.elapsed());
    // As go-keyring (gh's) does it: written twice to `collection/login`
    // with only its two attributes (replacing), then read through
    // Item.GetSecret, whose reply must be one struct, `(oayays)`.
    {
        use zbus::zvariant::{OwnedObjectPath, Value};
        let conn = zbus::blocking::Connection::session().unwrap();
        let svc = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", "/org/freedesktop/secrets", "org.freedesktop.Secret.Service").unwrap();
        let (_, session): (zbus::zvariant::OwnedValue, OwnedObjectPath) = svc.call("OpenSession", &("plain", Value::from(""))).unwrap();
        let login = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", "/org/freedesktop/secrets/collection/login", "org.freedesktop.Secret.Collection").unwrap();
        for token in ["one", "two"] {
            let attrs: std::collections::HashMap<&str, &str> = [("service", "gh:github.com"), ("username", "test")].into();
            let mut props: std::collections::HashMap<&str, Value> = std::collections::HashMap::new();
            props.insert("org.freedesktop.Secret.Item.Label", Value::from("Password for 'test' on 'gh:github.com'"));
            props.insert("org.freedesktop.Secret.Item.Attributes", Value::from(attrs));
            let secret = (session.clone(), Vec::<u8>::new(), token.as_bytes().to_vec(), "text/plain; charset=utf8");
            let _: (OwnedObjectPath, OwnedObjectPath) = login.call("CreateItem", &(props, secret, true)).unwrap();
        }
        let attrs: std::collections::HashMap<&str, &str> = [("service", "gh:github.com"), ("username", "test")].into();
        let found: Vec<OwnedObjectPath> = login.call("SearchItems", &(attrs,)).unwrap();
        assert_eq!(found.len(), 1, "replaced, not added: {found:?}");
        let reply = conn.call_method(Some("org.freedesktop.secrets"), found[0].as_str(), Some("org.freedesktop.Secret.Item"), "GetSecret", &(&session,)).unwrap();
        assert_eq!(reply.body().signature().to_string(), "(oayays)", "GetSecret's reply is one struct");
        let (secret,): ((OwnedObjectPath, Vec<u8>, Vec<u8>, String),) = reply.body().deserialize().unwrap();
        assert_eq!(secret.2, b"two");
    }
    // Stored, searched, replaced, cleared.
    assert!(tool(&bus, &["store", "--label=New", "application", "olo-test", "kind", "new"], Some("new-value")).0);
    assert_eq!(tool(&bus, &["lookup", "application", "olo-test", "kind", "new"], None).1, "new-value");
    assert!(tool(&bus, &["store", "--label=New", "application", "olo-test", "kind", "new"], Some("newer")).0);
    assert_eq!(tool(&bus, &["lookup", "application", "olo-test", "kind", "new"], None).1, "newer");
    let (_, found) = tool(&bus, &["search", "--all", "application", "olo-test"], None);
    assert!(found.contains("label = New") && found.contains("label = Old"), "{found}");
    assert!(tool(&bus, &["clear", "application", "olo-test", "kind", "old"], None).0);
    assert!(!tool(&bus, &["lookup", "application", "olo-test", "kind", "old"], None).0);
    // Locked, then unlocked by libsecret through a prompt (answered by
    // the prompter above with the test's password).
    let answered = PROMPTS.load(std::sync::atomic::Ordering::SeqCst);
    assert!(tool(&bus, &["lock", "--collection=/org/freedesktop/secrets/collection/login"], None).0);
    let (_, found) = tool(&bus, &["search", "application", "chrome"], None);
    assert!(!found.contains("chrome-key"), "locked: no secret given: {found}");
    assert_eq!(tool(&bus, &["lookup", "application", "chrome"], None).1, "chrome-key");
    assert_eq!(PROMPTS.load(std::sync::atomic::Ordering::SeqCst), answered + 1, "unlocking asked once");
    let status: serde_json::Value = serde_json::from_slice(&std::fs::read(format!("{DIR}/run/olo-secrets.json")).unwrap()).unwrap();
    assert_eq!(status["serving"], true);
    assert!(status["programs"].as_array().unwrap().iter().any(|p| p == "chrome"), "{status}");

    // Started again (an upgrade): the key kept for the login, nothing
    // asked, nothing copied, no GNOME Keyring.
    drop(s);
    let prompts = PROMPTS.load(std::sync::atomic::Ordering::SeqCst);
    let s = Secrets::start(&bus, &scratch);
    let said = s.wait_for("answering for the keyring");
    assert!(said.contains("0 copied"), "{said}");
    assert!(keyring_daemons().is_empty());
    assert_eq!(tool(&bus, &["lookup", "application", "chrome"], None).1, "chrome-key");
    assert_eq!(PROMPTS.load(std::sync::atomic::Ordering::SeqCst), prompts, "nothing asked");

    // Away (as it becomes a new version), a program asking waits for it:
    // D-Bus starts `olo-secrets --activated` (olo-session describes it in
    // the runtime folder's services), never GNOME Keyring.
    drop(s);
    assert!(keyring_daemons().is_empty(), "GNOME Keyring quit as olo-secrets took over");
    let services = std::path::PathBuf::from(format!("{DIR}/run/dbus-1/services"));
    std::fs::create_dir_all(&services).unwrap();
    std::fs::write(services.join("org.freedesktop.secrets.service"), format!("[D-BUS Service]\nName=org.freedesktop.secrets\nExec={} --activated\n", env!("CARGO_BIN_EXE_olo-secrets"))).unwrap();
    let conn = zbus::blocking::Connection::session().unwrap();
    conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ReloadConfig", &()).unwrap();
    let prompts = PROMPTS.load(std::sync::atomic::Ordering::SeqCst);
    let (asked_tx, asked) = mpsc::channel();
    {
        let bus = bus.clone();
        std::thread::spawn(move || {
            let _ = asked_tx.send(tool(&bus, &["lookup", "application", "chrome"], None));
        });
    }
    assert!(asked.recv_timeout(Duration::from_secs(2)).is_err(), "the lookup waits while nobody answers");
    assert!(keyring_daemons().is_empty(), "GNOME Keyring wasn't started for it");
    let s = Secrets::start(&bus, &scratch);
    s.wait_for("answering for the keyring");
    let (ok, out) = asked.recv_timeout(Duration::from_secs(10)).expect("the lookup answered once olo-secrets did");
    assert!(ok && out == "chrome-key", "the waiting lookup: {out}");
    assert!(keyring_daemons().is_empty(), "never GNOME Keyring");
    assert_eq!(PROMPTS.load(std::sync::atomic::Ordering::SeqCst), prompts, "nothing asked");

    let services = std::path::PathBuf::from(format!("{DIR}/run/dbus-1/services"));
    let _ = std::fs::remove_file(services.join("org.freedesktop.secrets.service"));
    drop(s);
}

/// A new keyring of GNOME Keyring's labelled `label`, its password given
/// by the prompter ("test"): its path.
fn make_keyring(bus: &str, label: &str) -> zbus::zvariant::OwnedObjectPath {
    use zbus::zvariant::{OwnedObjectPath, Value};
    let _ = bus;
    let conn = zbus::blocking::Connection::session().unwrap();
    let svc = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", "/org/freedesktop/secrets", "org.freedesktop.Secret.Service").unwrap();
    let mut props: std::collections::HashMap<&str, Value> = std::collections::HashMap::new();
    props.insert("org.freedesktop.Secret.Collection.Label", Value::from(label));
    let (made, prompt): (OwnedObjectPath, OwnedObjectPath) = svc.call("CreateCollection", &(props, "")).unwrap();
    if made.as_str() != "/" {
        return made;
    }
    let p = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", prompt.as_str(), "org.freedesktop.Secret.Prompt").unwrap();
    let mut done = p.receive_signal("Completed").unwrap();
    p.call::<_, _, ()>("Prompt", &("",)).unwrap();
    let msg = done.next().expect("the prompt completes");
    let (dismissed, result): (bool, zbus::zvariant::OwnedValue) = msg.body().deserialize().unwrap();
    assert!(!dismissed, "the keyring was made");
    OwnedObjectPath::try_from(result).expect("its path")
}

/// An item stored in the keyring `collection` (unlocked).
fn store_in(bus: &str, collection: &zbus::zvariant::OwnedObjectPath, label: &str, attributes: &[(&str, &str)], secret: &[u8]) {
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
    let _ = bus;
    let conn = zbus::blocking::Connection::session().unwrap();
    let svc = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", "/org/freedesktop/secrets", "org.freedesktop.Secret.Service").unwrap();
    let (_, session): (OwnedValue, OwnedObjectPath) = svc.call("OpenSession", &("plain", Value::from(""))).unwrap();
    let col = zbus::blocking::Proxy::new(&conn, "org.freedesktop.secrets", collection.as_str(), "org.freedesktop.Secret.Collection").unwrap();
    let attrs: std::collections::HashMap<&str, &str> = attributes.iter().copied().collect();
    let mut props: std::collections::HashMap<&str, Value> = std::collections::HashMap::new();
    props.insert("org.freedesktop.Secret.Item.Label", Value::from(label));
    props.insert("org.freedesktop.Secret.Item.Attributes", Value::from(attrs));
    let secret = (session, Vec::<u8>::new(), secret.to_vec(), "text/plain");
    let (_, prompt): (OwnedObjectPath, OwnedObjectPath) = col.call("CreateItem", &(props, secret, true)).unwrap();
    assert_eq!(prompt.as_str(), "/", "stored without a prompt");
}
