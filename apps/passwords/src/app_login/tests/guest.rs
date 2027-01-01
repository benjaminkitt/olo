//! Disposable Passwords checks for an isolated software display. No production
//! path recognizes the test settings or accepts a different keychain peer.

use super::*;
use olo_keychain::app_login::{Engine, Owner, Purpose};
use olo_kit::{View, WindowHandle};
use onepassword::{AutofillBehavior, Website};
use std::{
    env, fs,
    io::{self, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Instant,
};

fn control() -> mpsc::Receiver<u8> {
    let (send, receive) = mpsc::sync_channel(16);
    std::thread::spawn(move || {
        for byte in BufReader::new(io::stdin()).bytes().take(2048) {
            let Ok(byte) = byte else { break };
            if send.send(byte).is_err() {
                break;
            }
        }
    });
    receive
}

fn beneath_work(key: &str) -> PathBuf {
    let path = PathBuf::from(env::var_os(key).expect("missing private path"));
    assert!(path.is_absolute() && path.starts_with("/work") && path.components().count() > 2);
    assert_eq!(path.canonicalize().unwrap(), path);
    path
}

fn fresh() -> PathBuf {
    let work = Path::new("/work");
    let meta = work.symlink_metadata().unwrap();
    assert!(meta.is_dir() && meta.uid() != 0 && meta.uid() == fs::metadata("/proc/self").unwrap().uid());
    assert_eq!(work.canonicalize().unwrap(), work);
    let mark = work.join("olo-private-login-test");
    let file = mark.symlink_metadata().unwrap();
    assert!(file.is_file() && file.uid() == meta.uid() && file.mode() & 0o077 == 0 && file.len() == 16);
    assert_eq!(fs::read(mark).unwrap(), b"sealed-test-only");
    assert!(fs::read_to_string("/proc/net/dev").unwrap().lines().skip(2).all(|l| l.trim_start().starts_with("lo:")));
    assert!(fs::read_to_string("/proc/net/route").unwrap().lines().skip(1).all(|l| l.starts_with("lo\t")));
    assert!(fs::read_to_string("/proc/self/status").unwrap().lines().any(|l| l.trim() == "CapEff:\t0000000000000000"));
    for path in ["/dev/dri", "/dev/input", "/run/dbus/system_bus_socket"] {
        assert!(!Path::new(path).exists());
    }
    for key in ["OLO_SCREEN", "OLO_PASSWORDS_KEYFILE", "OLO_PASSWORDS_FD", "OLO_UPGRADE_FD", "OLO_RESTORE", "OLO_REAL_SESSION", "DISPLAY"] {
        assert!(env::var_os(key).is_none());
    }
    for key in ["HOME", "XDG_RUNTIME_DIR"] {
        let _ = beneath_work(key);
    }
    assert_eq!(env::var("OLO_POOL_PORT").as_deref(), Ok("0"));
    assert_eq!(env::var("OLO_POOL_PROXY_PORT").as_deref(), Ok("0"));
    assert_eq!(env::var("OLO_KEYCHAIN_SOCKET").as_deref(), Ok("/work/keychain.sock"));
    assert_eq!(env::var("XDG_CONFIG_HOME").as_deref(), Ok("/work/passwords-config"));
    assert!(!Path::new("/work/keychain.sock").try_exists().unwrap());
    fs::DirBuilder::new().mode(0o700).create("/work/passwords-config").unwrap();
    let home = Path::new("/work/passwords-config/olo");
    fs::DirBuilder::new().mode(0o700).create(home).unwrap();
    let file = home.join("passwords.vault");
    assert_eq!(crate::vault::path(), file);
    let settings = home.join("passwords.json");
    assert_eq!(crate::settings_path(), settings);
    olo_kit::store::write_private(&settings, br#"{"local_only":true,"size":[850,580]}"#).unwrap();
    file
}

fn database(installation: [u8; 16]) -> Scope {
    Scope {
        owner: Owner { installation, epoch: 3, app_id: "databases".into(), app: "Databases (otalk)".into() },
        hostname: "ledger.invalid".into(),
        port: 5432,
        user: "admin".into(),
        purpose: Purpose::Database { engine: Engine::PostgreSql, database: "ledger".into() },
    }
}

fn ssh(host_id: &str) -> Scope {
    Scope {
        owner: Owner { installation: [4; 16], epoch: 1, app_id: "rex".into(), app: "Rex (otalk)".into() },
        hostname: "ci.example.test".into(),
        port: 22,
        user: "deploy".into(),
        purpose: Purpose::RexSsh { host_id: host_id.into(), host_key: [6; 32] },
    }
}

fn insert(v: &mut Vault, name: &str, user: &str, test_value: &str, site: &str) {
    let mut item = add(v, name, user, test_value);
    item.websites.push(Website { url: format!("https://{site}"), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite });
    v.put(&item).unwrap();
}

/// The ordinary debug Passwords app opens the new store through its lock
/// panel in the same private desktop used by tools/dev/otalk-rex-vault.
#[test]
#[ignore = "only in the isolated OTalk desktop with a new synthetic home"]
fn sealed_login_fixture() {
    let mode = env::var("OLO_TEST_LOGIN_FIXTURE").unwrap();
    assert!(matches!(mode.as_str(), "database" | "ssh" | "rdp" | "review"));
    let file = fresh();
    let key = olo_login_key::vault_key(b"x", olo_login_key::vault_salt(&file).unwrap());
    let mut v = Vault::verified(file.clone(), &key, None).unwrap();
    match mode.as_str() {
        "database" | "review" => insert(&mut v, "Staging database", "admin", "mock-db-244", "db.example.test"),
        "ssh" => insert(&mut v, "Build server", "deploy", "mock-ssh-244", "ci.example.test"),
        // This is the standalone test server's disposable fixture.
        "rdp" => insert(&mut v, "Office desktop", "otalk", "ABCDE-FGHJK-MNPQR-STUVW", "desktop.invalid"),
        _ => unreachable!(),
    }
    if mode == "review" {
        // Only the newly created test app's installation number is supplied.
        // Its single old permission is for a reserved, unreachable address.
        let input = control();
        let installation = std::array::from_fn(|_| input.recv_timeout(Duration::from_secs(2)).expect("missing test installation"));
        let old = database(installation);
        assert!(old.valid());
        v.allow_app_login(&old, &v.app_login_choices(&old)[0]).unwrap();
        olo_kit::store::flush();
    }
    drop(v);
    let v = Vault::verified(file, &key, None).unwrap();
    assert_eq!(v.data.entries.len(), 1);
    assert_eq!(v.app_login_grants().len(), usize::from(mode == "review"));
}

/// A native preview reports only the positions of its synthetic controls.
/// Every command is either a request to measure again or to advance the
/// fixed sequence. No choice can grant permission to a client.
fn frame<V: View>(input: &mpsc::Receiver<u8>, window: &WindowHandle<V>, stage: &'static str) {
    let until = Instant::now() + Duration::from_secs(150);
    loop {
        assert!(Instant::now() < until, "timed out waiting for the private preview");
        let report = drawn(window, move |cx| {
            assert!(agent::tree(cx).nodes.is_empty());
            let nodes = cx.agent_nodes();
            let mut buttons = Vec::new();
            for n in &nodes {
                let name = n.name.as_ref().map(|s| s.as_str()).unwrap_or_default();
                assert!(!name.contains("mock-") && !name.contains("private-route"));
                let role = match n.role {
                    "RadioButton" => Some("Choice"),
                    "Button" => ["Continue", "Allow Once", "Always Allow", "Cancel", "Take Back", "Done"].into_iter().find(|label| olo_kit::words::tr(label) == name),
                    _ => None,
                };
                let Some(role) = role else { continue };
                let b = n.bounds;
                let rect = [f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height)];
                buttons.push(serde_json::json!([role, rect, n.enabled, n.checked]));
            }
            let size = cx.viewport_size();
            serde_json::json!({
                "stage":stage, "surface":cx.surface_id(), "language":olo_kit::words::current().code,
                "size":[f32::from(size.width),f32::from(size.height)], "scale":cx.scale_factor(),
                "dark": olo_kit::theme::palette().mode != olo_theme::ThemeMode::Light,
                "controls":buttons, "cuts":cx.cut_texts().len()
            })
        });
        println!("PREVIEW {report}");
        io::stdout().flush().unwrap();
        match input.recv_timeout(Duration::from_secs(20)).expect("private preview controller timed out") {
            b'+' => return,
            b'?' => {}
            _ => panic!("unknown private preview step"),
        }
    }
}

fn wait_for<T>(read: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = read() {
            return found;
        }
        assert!(Instant::now() < deadline, "the synthetic Passwords window did not settle");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "only on a disposable software desktop with the private screenshot driver"]
fn protected_login_windows() {
    assert_eq!(env::var("OLO_TEST_LOGIN_FIXTURE").as_deref(), Ok("windows"));
    assert_eq!(env::var("OLO_HEADLESS_RENDERER").as_deref(), Ok("software"));
    assert!(env::var_os("OLO_HEADLESS").is_none());
    for var in ["OLO_SOCKET", "DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"] {
        let value = env::var(var).unwrap();
        assert!(value.trim_start_matches("unix:path=").starts_with("/work/"));
    }
    let file = fresh();
    let key = test_app::verified_key();
    let mut v = Vault::verified(file, &key, None).unwrap();
    let db = database([1; 16]);
    insert(&mut v, "Staging database", "admin", "mock-db-244", "db.example.test");
    insert(&mut v, "Build server", "deploy", "mock-ssh-244", "ci.example.test");
    insert(&mut v, "Office desktop", "otalk", "mock-desktop", "desktop.invalid");
    let mut office = scope();
    office.port = 65535;
    let prefix = format!("{}.", "a".repeat(60)).repeat(3);
    office.hostname = format!("{prefix}{}.invalid", "z".repeat(61));
    for host in ["west.invalid", "east.invalid"] {
        insert(&mut v, "Office", &office.account(), "mock-private", host);
    }
    let mut desktop = scope();
    desktop.owner.app = "Remote Desktop (otalk)".into();
    desktop.owner.app_id = "remote-desktop".into();
    desktop.user = "otalk".into();
    desktop.purpose = Purpose::RemoteDesktop { domain: String::new(), certificate: [1; 32] };
    let server = ssh("build-first");
    let item = v.app_login_choices(&server).pop().unwrap();
    let id = v.allow_app_login(&server, &item).unwrap();
    assert!(v.app_login_allowed(&ssh("build-alias")).is_none());
    assert!(v.take_back_app_login(None, id).unwrap());
    let choices = [("database", db.clone()), ("rdp", desktop), ("ssh", server), ("duplicates", office)].map(|(label, request)| {
        let available = v.app_login_choices(&request);
        assert_eq!(available.len(), if label == "duplicates" { 2 } else { 1 });
        (label, request, available)
    });
    v.allow_app_login(&db, &choices[0].2[0]).unwrap();
    drop(v);
    olo_kit::store::flush();

    let input = control();
    std::thread::spawn(crate::main);
    let main = wait_for(|| crate::app_if_free().and_then(|a| a.main.clone()));
    test_app::unlock(&mut app());
    lint::until_drawn(&main, "private store ready", |_, _| {
        let a = app();
        a.conn == Conn::Ready && !a.loading && a.app_login.grants.len() == 1
    });
    for (kind, scope, choices) in &choices {
        println!("SAMPLE {kind}");
        let question = app().questions.begin();
        let picker = view::Picker::open(question, scope, choices);
        frame(&input, &picker, "picker");
        let choice = choices.len() - 1;
        picker.messenger().send(choice);
        lint::until_drawn(&picker, "private selection", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "RadioButton" && n.checked == Some(true)));
        frame(&input, &picker, "selected");
        picker.close();
        wait_for(|| (!picker.is_open()).then_some(()));
        let question = app().questions.begin();
        let confirmation = view::confirm(question, scope, choices, choice);
        frame(&input, &confirmation, "permission");
        confirmation.close();
        wait_for(|| (!confirmation.is_open()).then_some(()));
    }
    app().show_allowed();
    let list = app().allowed_window.clone().unwrap();
    println!("SAMPLE grants");
    frame(&input, &list, "allowed");
    app().do_lock();
    wait_for(|| (!list.is_open()).then_some(()));
    let a = app();
    assert!(a.lock.locked && a.app_login.grants.is_empty() && a.app_login.asking.is_none());
    println!("LOCKED");
}
