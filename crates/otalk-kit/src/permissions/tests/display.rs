//! The private desktop captures only synthetic data. No Passwords service
//! or OTalk script can supply a row or answer this test's checkpoints.
use super::*;
use std::{
    io::{Read, Write},
    os::unix::fs::{FileTypeExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::{atomic::AtomicUsize, mpsc},
    time::Duration,
};

fn desktop() -> UnixStream {
    let name = std::thread::current();
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert_eq!(args, ["--ignored", "--exact", name.name().unwrap()]);
    let env = |name: &str| std::env::var(name).unwrap();
    assert_eq!(env("OLO_TEST_DESKTOP"), "access-review");
    for name in ["OLO_REAL_SESSION", "OLO_SESSION", "OLO_HEADLESS", "SSH_AUTH_SOCK"] {
        assert!(std::env::var_os(name).is_none());
    }
    let runtime = PathBuf::from(env("XDG_RUNTIME_DIR"));
    for path in [PathBuf::from(env("HOME")), PathBuf::from(env("XDG_CONFIG_HOME")), runtime.clone()] {
        assert!(path.starts_with("/work") && path.canonicalize().unwrap() == path);
    }
    let display = runtime.join(env("WAYLAND_DISPLAY"));
    let socket = PathBuf::from(env("OLO_SOCKET"));
    for path in [display, socket] {
        assert!(path.starts_with(&runtime) && path.canonicalize().unwrap() == path && path.symlink_metadata().unwrap().file_type().is_socket());
    }
    let unused = Path::new("/work/no-keychain");
    assert_eq!(olo_keychain::socket_path(), unused);
    assert!(!unused.try_exists().unwrap());
    let control = UnixStream::connect("/work/review.sock").unwrap();
    control.set_read_timeout(Some(Duration::from_secs(90))).unwrap();
    control.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    control
}

fn picture(controller: &mut UnixStream, step: u8) {
    controller.write_all(&[step]).unwrap();
    let mut ack = [0];
    controller.read_exact(&mut ack).expect("waiting for the private desktop picture");
    assert_eq!(ack, [step]);
}

fn frame(window: &WindowHandle<Access>, rows: usize, label: &'static str) {
    lint::until_drawn(window, "the access panel", move |v, cx| {
        let nodes = cx.agent_nodes();
        v.ready() && nodes.iter().filter(|n| n.role == "Row").count() == rows && nodes.iter().any(|n| n.name.as_ref().map(|s| s.as_str()) == Some(label))
    });
    assert_eq!(lint::nodes(window).is_empty(), rows > 0);
    let saved = lint::drawn(window, |cx| cx.update_main_view(|v: &mut Access, cx| v.save_state(cx)).unwrap());
    assert_eq!(saved, serde_json::to_string(&crate::drafts::Panel::Access(Owner::Document(1))).ok());
}

#[test]
#[ignore = "manual: protected Review Access on a disposable private desktop"]
fn a_changed_server_can_be_reviewed_and_revoked_without_disclosing_the_account() {
    let mut controller = desktop();
    let directory = tempfile::tempdir_in("/work").unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = RememberedAccess::open(directory.path(), "default", "budget", "local");
    let app = InstalledApp::new(store.clone(), "budget", "Ledger", 7).unwrap();
    let owner = login_owner(&app);
    let row = |id: u8, key: u8| app_login::Grant {
        id: [id; 16],
        login: "Accounts".into(),
        scope: app_login::Scope {
            owner: owner.clone(),
            hostname: "reports.east.office.example.invalid".into(),
            port: 3389,
            user: "reader".into(),
            purpose: app_login::Purpose::RemoteDesktop { domain: "LEDGER".into(), certificate: [key; 32] },
        },
    };
    let first = row(1, 0x11);
    let replacement = row(2, 0x22);
    let mut foreign = replacement.clone();
    foreign.scope.owner.installation[0] ^= 1;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let policy = directory.path().join("policy");
    let service = Passwords {
        policy: policy.clone(),
        exchange: Arc::new(move |requested, revoke, _| {
            assert!(requested == owner);
            match (seen.fetch_add(1, Ordering::SeqCst), revoke) {
                (0, None) => Err(app_login::Error::Locked),
                (1, None) => Ok(Vec::new()),
                (2, None) => Ok(vec![first.clone(), replacement.clone()]),
                (3, Some(id)) if id == first.id => Ok(Vec::new()),
                (4, None) => Ok(vec![foreign.clone()]),
                (5, None) => Err(app_login::Error::Declined),
                _ => panic!("unexpected review request"),
            }
        }),
    };
    let (send, receive) = mpsc::channel();
    let (end, exited) = mpsc::channel();
    let remembered = store.clone();
    std::thread::spawn(move || {
        olo_kit::run("olo.otalk-access-test", move |_| {
            let window = open("Ledger (budget)", Arc::new(Host(None)), Owner::Document(1), None, remembered, Some(app), None);
            window.update(move |v, _| v.passwords = Some(service));
            send.send(window).unwrap();
        });
        end.send(()).unwrap();
    });
    let window = receive.recv_timeout(lint::HANG_GUARD).unwrap();
    let review = tr!("Review Saved Logins…");
    lint::until_drawn(&window, "the native review action", |v, cx| v.passwords.is_some() && v.ready() && cx.is_window_shown());
    frame(&window, 0, review);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    picture(&mut controller, 1);
    click(&window, review);
    frame(&window, 0, tr!("Passwords is locked."));
    picture(&mut controller, 2);
    click(&window, review);
    frame(&window, 0, tr!("This app has no saved login permissions."));
    picture(&mut controller, 3);
    click(&window, review);
    frame(&window, 2, review);
    lint::drawn(&window, |cx| {
        let labels = cx.agent_nodes();
        let rows: Vec<_> = labels.iter().filter(|n| n.role == "Row").map(|n| n.name.as_ref().map(|s| s.as_str()).unwrap()).collect();
        assert!(rows[0].contains("11:11:11:11:11:11") && rows[1].contains("22:22:22:22:22:22"));
    });
    picture(&mut controller, 4);
    let prompt = confirmation(&window, "11:11:11:11:11:11");
    picture(&mut controller, 5);
    click(&prompt, tr!("Cancel"));
    frame(&window, 2, review);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    click(&confirmation(&window, "11:11:11:11:11:11"), tr!("Revoke"));
    frame(&window, 1, tr!("Access revoked."));
    picture(&mut controller, 6);

    // A lock can arrive while the second question is still open.
    let _pending = confirmation(&window, "reports.east.office.example.invalid:3389");
    let marker = directory.path().join("update");
    std::fs::write(&marker, []).unwrap();
    std::fs::rename(marker, policy).unwrap();
    frame(&window, 0, tr!("Access changed. Review the current permissions."));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    picture(&mut controller, 7);
    click(&window, review);
    frame(&window, 0, tr!("This permission changed. Review it again."));
    picture(&mut controller, 8);
    click(&window, review);
    frame(&window, 0, tr!("Passwords couldn’t list this app’s login permissions."));
    picture(&mut controller, 9);
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    assert!(store.list().is_empty());
    window.close();
    exited.recv_timeout(lint::HANG_GUARD).expect("waiting for Review Access to close");
}
