use super::*;
use crate::{
    db::Filter,
    remote::{Connection, SignIn},
};
use olo_kit::{View as _, WindowOptions, app_access::RememberedAccess, lint, open_window, parts::Part};
use std::{io::Read, sync::mpsc, time::Duration};

fn installation() -> (tempfile::TempDir, RememberedAccess, InstalledApp) {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let access = RememberedAccess::open(dir.path(), "test", "database-test", "local");
    let native = InstalledApp::new(access.clone(), "database-test", "Database Test", 1).unwrap();
    (dir, access, native)
}

fn connection(server: Server, saved: Saved) -> Connection {
    Connection(Arc::new(Settings { server, host: "127.0.0.1".into(), port: 8492, database: "Sales".into(), username: Zeroizing::new("Analyst".to_owned()), sign_in: SignIn::Saved(saved) }))
}

#[test]
fn each_database_read_needs_the_same_app_account_and_destination() {
    let (_dir, _access, app) = installation();
    let mut owner = Logins::default();
    let stop = Arc::new(AtomicBool::new(false));
    for (server, expected) in [(Server::Postgres, Engine::PostgreSql), (Server::Mysql, Engine::MySql)] {
        let mut saved = owner.grant(app.clone());
        let installation = app.installation();
        let (send, calls) = mpsc::channel();
        saved.peer = Some(Arc::new(move |mut scope, _| {
            assert_eq!(scope.owner.installation, installation);
            assert_eq!(scope.owner.app_id, "database-test");
            assert_eq!(scope.owner.epoch, 1);
            assert_eq!(scope.hostname, "127.0.0.1");
            assert_eq!(scope.port, 8492);
            assert_eq!(scope.user, "Analyst");
            assert!(matches!(&scope.purpose,Purpose::Database {engine,database} if *engine==expected && database=="Sales"));
            send.send(()).unwrap();
            scope.purpose = Purpose::Database { engine: expected, database: "Elsewhere".into() };
            Ok(app_login::Credential::new(scope, "sample".into()).unwrap())
        }));
        let session = connection(server, saved);
        let query = |sql| session.query(sql, 0, &stop).err().unwrap().to_string();
        let _ = query("DELETE FROM sales");
        assert!(calls.try_recv().is_err());
        let message = tr!("This permission changed. Review it again.");
        assert_eq!(session.browse("", 0, &Filter::default(), &stop).err().unwrap().to_string(), message);
        assert_eq!(query("SELECT 1"), message);
        assert_eq!(calls.try_iter().count(), 2);
        owner.clear();
        assert_eq!(query("SELECT 1"), message);
        assert!(calls.try_recv().is_err());
    }
}

#[test]
fn stopping_or_revoking_a_database_login_closes_the_waiting_request() {
    let _lint = lint::Lint::new();
    #[derive(Clone, Copy)]
    enum Cancel {
        Stop,
        Revoke,
        HideBeforeRegistration,
    }
    for action in [Cancel::Stop, Cancel::Revoke, Cancel::HideBeforeRegistration] {
        let (_dir, access, app) = installation();
        let key = "model:databases";
        access.remember(key, "Databases").unwrap();
        let seen = access.clone();
        let epoch = access.epoch(key);
        let app = app.for_control(2, move || seen.epoch(key) == epoch, || true).unwrap();
        let (sent, waiting) = mpsc::channel();
        let (resume, pause) = mpsc::channel();
        let pause = Mutex::new(pause);
        let (mut peer, client) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let window = open_window(WindowOptions::new("Databases", 850., 512.), Workspace::new);
        window.update(move |v, cx| {
            let mut saved = v.logins.grant(app);
            saved.peer = Some(Arc::new(move |_, keep| {
                if matches!(action, Cancel::HideBeforeRegistration) {
                    sent.send(()).unwrap();
                    pause.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                    keep(client.try_clone().unwrap());
                } else {
                    keep(client.try_clone().unwrap());
                    sent.send(()).unwrap();
                }
                let _ = (&client).read(&mut [0]);
                Err(Error::Canceled)
            }));
            v.connected(connection(Server::Mysql, saved), cx);
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        match action {
            Cancel::Stop => {
                lint::drawn(&window, |cx| cx.command("stop"));
            }
            Cancel::Revoke => {
                access.revoke(key).unwrap();
            }
            Cancel::HideBeforeRegistration => {
                lint::drawn(&window, |cx| {
                    cx.update_main_view(|v: &mut Workspace, cx| {
                        v.window_shown(false, cx);
                        v.window_shown(true, cx);
                    })
                    .unwrap()
                });
                resume.send(()).unwrap();
            }
        }
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        lint::until_drawn(&window, "the canceled login", |v, _| v.job.is_none());
        let state = lint::drawn(&window, |cx| {
            cx.update_main_view(|v: &mut Workspace, cx| {
                assert!(v.connections.is_empty() && v.browser.is_none());
                (v.snapshot(cx), v.recovery(cx)())
            })
            .unwrap()
        });
        assert!(!format!("{state:?}").contains("Analyst"));
        window.close();
    }
}

#[test]
fn only_the_current_workspace_can_receive_a_saved_database_result() {
    let _lint = lint::Lint::new();
    let (_dir, _access, app) = installation();
    for (typed, replaced) in [(false, false), (false, true), (true, false)] {
        let window = open_window(WindowOptions::new("Databases", 850., 512.), Workspace::new);
        let app = app.clone();
        window.update(move |v, cx| {
            let mut session = connection(Server::Mysql, v.logins.grant(app));
            if typed {
                Arc::get_mut(&mut session.0).unwrap().sign_in = SignIn::Typed(Zeroizing::new("example".to_owned()));
            }
            // Deliver a completed read through the normal job queue. The
            // result can reach this window only after the changes below.
            v.run_with_login(
                "Connecting…",
                session.saved_login(),
                move |_| {
                    let data = crate::db::Browser::remote(session.label(), String::new(), vec![], vec![], vec![], None);
                    Ok(crate::Done::Connected(data, Some(session), None))
                },
                cx,
            );
            if replaced {
                v.set_app_login(|_| None);
            } else {
                v.window_shown(false, cx);
                v.window_shown(true, cx);
            }
        });
        lint::until_drawn(&window, "the completed connection", |v, _| v.job.is_none());
        let attached = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, _| v.browser.is_some()).unwrap());
        assert_eq!(attached, typed);
        window.close();
    }
}

#[test]
fn declining_a_database_picker_reports_the_problem_while_cancel_is_quiet() {
    let (_dir, _access, app) = installation();
    let mut owner = Logins::default();
    for canceled in [true, false] {
        let mut saved = owner.grant(app.clone());
        saved.peer = Some(Arc::new(move |_, _| Err(if canceled { Error::Canceled } else { Error::Declined })));
        let stop = Arc::new(AtomicBool::new(false));
        let error = connection(Server::Mysql, saved).browse("", 0, &Filter::default(), &stop).err().unwrap();
        if !canceled {
            assert_eq!(error.to_string(), tr!("Passwords couldn’t provide this login."));
        }
        assert_eq!(stop.load(Ordering::Acquire), canceled);
    }
}

fn reopen_editor(app: &InstalledApp, current: InstalledApp, local: Option<std::path::PathBuf>) -> (olo_kit::WindowHandle<Workspace>, Connection, mpsc::Receiver<Scope>) {
    // A mixed document loses its visible binding when the person
    // switches pages. The old connection must stay retired.
    let visible = Arc::new(());
    let lease = Arc::downgrade(&visible);
    let old = app.for_control(1, move || lease.strong_count() > 0, || true).unwrap();
    let (result, calls) = mpsc::channel();
    let window = open_window(WindowOptions::new("Databases", 850., 512.), Workspace::new);
    window.update(move |v, cx| {
        v.set_app_login(move |_| Some(current.clone()));
        let mut start = Part { kind: "DatabaseStart".into(), key: "start".into(), ..Part::default() };
        start.props.insert("server".into(), true.into());
        start.children.push(Part { kind: "SavedLogin".into(), key: "saved-login".into(), ..Part::default() });
        let picker = Part { kind: "ConnectionPicker".into(), ..Part::default() };
        v.set_composition(Some(Arc::new(Part { kind: "DocumentModel".into(), children: vec![start, picker], ..Part::default() })), cx);
        let mut saved = v.logins.grant(old);
        saved.peer = Some(Arc::new(move |scope, _| {
            result.send(scope).unwrap();
            Err(Error::Canceled)
        }));
        let session = connection(Server::Mysql, saved);
        let data = crate::db::Browser::remote(session.label(), String::new(), vec![], vec![], vec![], None);
        v.attach(data, Some(session), None, cx);
    });
    lint::drawn(&window, |cx| cx.headless_active(true));
    lint::until_drawn(&window, "the current database", |v, cx| v.browser.is_some() && cx.is_window_active());
    if let Some(path) = local {
        window.update(move |v, cx| v.open_path(path, false, cx));
        lint::until_drawn(&window, "the local database", |v, _| v.free() && v.source == Some(1));
    }
    let stale = lint::drawn(&window, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            drop(visible);
            v.window_shown(false, cx);
            v.window_shown(true, cx);
            v.connections[0].remote.clone().unwrap()
        })
        .unwrap()
    });
    assert!(calls.try_recv().is_err());
    (window, stale, calls)
}

#[test]
fn selecting_a_saved_database_after_hiding_a_local_source_checks_the_login_again() {
    let _lint = lint::Lint::new();
    let (dir, _access, app) = installation();
    let local = dir.path().join("Plants.sqlite");
    rusqlite::Connection::open(&local).unwrap().execute_batch("CREATE TABLE plants(name TEXT)").unwrap();
    let (window, stale, calls) = reopen_editor(&app, app.clone(), Some(local));
    let at = lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "ComboBox" && n.value.as_ref().is_some_and(|s| s == "Plants.sqlite")).unwrap().bounds.center());
    lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::until_drawn(&window, "the connection menu", |_, cx| olo_kit::menu::shown(cx).is_some());
    assert!(lint::drawn(&window, |cx| {
        let menu = olo_kit::menu::shown(cx).unwrap();
        menu.items.iter().any(|item| match item {
            olo_kit::menu::MenuItem::Action(a) if a.label.contains("Sales") => olo_kit::menu::choose_shown(cx, &a.command),
            _ => false,
        })
    }));
    let scope = calls.recv_timeout(Duration::from_secs(3)).expect("selecting Sales should ask Passwords again");
    assert!(scope.owner.installation == app.installation() && scope.owner.epoch == 1);
    assert!(matches!(scope.purpose, Purpose::Database { engine: Engine::MySql, database } if database == "Sales"));
    // Canceling the chooser leaves the local file selected.
    lint::until_drawn(&window, "return to Plants", |v, cx| v.free() && cx.agent_nodes().iter().any(|n| n.role == "ComboBox" && n.value.as_ref().is_some_and(|s| s == "Plants.sqlite")));
    assert!(stale.browse("", 0, &Filter::default(), &Arc::new(AtomicBool::new(false))).is_err());
    assert!(calls.try_recv().is_err());
    window.close();
}

#[test]
fn refresh_after_a_hidden_database_asks_again_only_for_the_same_owner() {
    let _lint = lint::Lint::new();
    let (_dir, _access, app) = installation();
    let (_copy, _other, replacement) = installation();
    for (current, reopened, hide_again, ask) in [
        (app.clone(), false, false, true),
        (app.clone(), true, false, true),
        (app.clone(), false, true, false),
        (replacement, false, false, false),
        (app.for_control(2, || true, || true).unwrap(), false, false, false),
    ] {
        let (window, stale, calls) = reopen_editor(&app, current, None);
        if reopened {
            window.update(|v, cx| assert!(v.command("connect", cx)));
            check_and_cancel_form(&window, true, None);
            lint::drawn(&window, |cx| cx.headless_active(true));
            lint::until_drawn(&window, "return from the new form", |v, cx| v.free() && cx.is_window_active());
        }
        assert!(calls.try_recv().is_err());
        window.update(move |v, cx| {
            assert!(v.command("refresh", cx));
            if hide_again {
                v.window_shown(false, cx);
                v.window_shown(true, cx);
            }
        });
        lint::until_drawn(&window, "the requested refresh", |v, _| v.free());
        if ask {
            let scope = calls.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(scope.owner.installation == app.installation() && scope.owner.epoch == 1);
            assert_eq!((scope.hostname.as_str(), scope.port, scope.user.as_str()), ("127.0.0.1", 8492, "Analyst"));
            assert!(matches!(scope.purpose, Purpose::Database { engine: Engine::MySql, database } if database == "Sales"));
        }
        let result = stale.browse("", 0, &Filter::default(), &Arc::new(AtomicBool::new(false)));
        assert!(result.is_err() && calls.try_recv().is_err());
        window.close();
    }
}

#[test]
fn only_an_installed_database_with_a_saved_login_control_offers_passwords() {
    let _lint = lint::Lint::new();
    let (_dir, access, app) = installation();
    for (installed, declared, retire) in [(true, false, false), (false, true, false), (true, true, false), (true, true, true)] {
        let key = "model:databases";
        let identity = if retire {
            access.remember(key, "Databases").unwrap();
            let seen = access.clone();
            let epoch = access.epoch(key);
            app.for_control(2, move || seen.epoch(key) == epoch, || true)
        } else {
            installed.then(|| app.clone())
        };
        let window = open_window(WindowOptions::new("Databases", 850., 512.), Workspace::new);
        window.update(move |v, cx| {
            v.set_app_login(move |_| identity.clone());
            let mut start = Part { kind: "DatabaseStart".into(), key: "start".into(), ..Part::default() };
            start.props.insert("server".into(), true.into());
            if declared {
                start.children.push(Part { kind: "SavedLogin".into(), key: "saved-login".into(), ..Part::default() });
            }
            v.set_composition(Some(Arc::new(start)), cx);
            assert!(v.command("connect", cx));
        });
        check_and_cancel_form(&window, installed && declared, retire.then_some((&access, key)));
        window.close();
    }
}

fn check_and_cancel_form(window: &olo_kit::WindowHandle<Workspace>, expected: bool, revoke: Option<(&RememberedAccess, &str)>) {
    fn offered(cx: &WindowCx) -> bool {
        cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == tr!("Choose from Passwords…")))
    }

    // The workspace opens its dialog on its own looper after the command.
    lint::drawn(window, |_| ());
    let owner = window.looper().clone();
    let forms = olo_kit::ask_windows(lint::DRAWN_GUARD, move |cx| {
        if !owner.is_current() {
            return None;
        }
        cx.update_main_view(|_: &mut crate::remote::form::Login, cx| cx.view_handle())
    });
    let [form] = forms.as_slice() else { panic!("Expected one Connect to Server dialog for this workspace") };
    lint::drawn(form, |cx| cx.headless_active(true));
    lint::until_drawn(form, "the active sign-in form", |_, cx| cx.is_window_active() && cx.is_window_shown());
    lint::settle(form);
    assert_eq!(lint::drawn(form, |cx| offered(cx)), expected);
    if let Some((access, key)) = revoke {
        access.revoke(key).unwrap();
        lint::until_drawn(form, "the revoked login choice to disappear", |_, cx| !offered(cx));
        // The fitted dialog moves Cancel when it loses the extra row.
        lint::settle(form);
    }
    let canceled = lint::drawn(form, |cx| {
        let nodes = cx.agent_nodes();
        let cancel = nodes.iter().find(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == tr!("Cancel"))).unwrap();
        cx.headless_click(cancel.bounds.center())
    });
    canceled.recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::until_drawn(window, "return from the native dialog", |v, _| !v.panel);
}
