use super::*;
use olo_keychain::SshOrigin;
use std::{io::Read, time::Duration};

pub(super) fn fixture(access: RememberedAccess, passwords: impl Fn(Query, &mut dyn FnMut(UnixStream)) -> Option<Response> + Send + Sync + 'static) -> Arc<Installation> {
    Arc::new(Installation { access, app_id: "rex".into(), app: "Rex".into(), passwords: Box::new(passwords), retired: AtomicBool::new(false) })
}

fn peer() -> Verified {
    Verified { hostname: "build.example".into(), port: 2222, user: "alice".into(), key: "ssh-ed25519 synthetic".into() }
}

fn id() -> Connection {
    *uuid::Uuid::new_v4().as_bytes()
}

fn grant(remember: bool) -> Option<Response> {
    Some(Response::AppSsh { reply: Reply::Granted { proof: Proof("synthetic-receipt".into()), remember } })
}

fn approving(access: RememberedAccess) -> Arc<Installation> {
    fixture(access, |query, _| match query {
        Query::Authorize { .. } => grant(true),
        Query::Check { .. } => Some(Response::AppSsh { reply: Reply::Valid }),
        _ => panic!("unexpected request"),
    })
}

#[test]
fn only_the_same_installation_and_verified_account_can_resume_a_remembered_choice() {
    let dir = crate::test_dir::new("ssh-resume");
    let open = || RememberedAccess::open(dir.path(), "main", "rex", "olo");
    let access = open();
    let first = id();
    let next = id();
    let app = fixture(access.clone(), move |query, _| match query {
        Query::Authorize { connection, .. } if connection == first => grant(true),
        Query::Check { ticket } if ticket.remember && ticket.connection == first => Some(Response::AppSsh { reply: Reply::Valid }),
        _ => panic!("unexpected request"),
    });
    let original = app.target("saved-1", &peer()).unwrap().authorize(first, || true).unwrap();
    let listing = access.list();
    assert_eq!(listing.len(), 1);
    let (key, label) = &listing[0];
    assert!(key.starts_with("ssh:forward:"));
    assert_eq!(label, "alice@build.example:2222 (saved-1)");
    assert!(!format!("{original:?} {listing:?}").contains("synthetic-receipt"));
    let offer = original.offer();
    cancel(first);
    assert!(!original.current());

    let reopened = fixture(open(), move |query, _| match query {
        Query::Check { ticket } if ticket.remember && ticket.connection == next && ticket.proof.0 == "synthetic-receipt" => Some(Response::AppSsh { reply: Reply::Valid }),
        _ => panic!("reconnecting must not prompt again"),
    });
    for (host, changed) in [
        ("saved-2", peer()),
        ("saved-1", Verified { user: "bob".into(), ..peer() }),
        ("saved-1", Verified { hostname: "other.example".into(), ..peer() }),
        ("saved-1", Verified { port: 22, ..peer() }),
        ("saved-1", Verified { key: "ssh-ed25519 replacement".into(), ..peer() }),
    ] {
        assert!(reopened.target(host, &changed).unwrap().restore(id()).is_none());
    }
    let restored = reopened.target("saved-1", &peer()).unwrap().restore(next).unwrap();
    assert!(restored.check());
    assert_eq!(restored.offer(), offer);
    cancel(next);
    restored.revoke().unwrap();
    assert!(access.list().is_empty() && access.receipt(key).is_none());
    let reissued = approving(open()).target("saved-1", &peer()).unwrap().authorize(id(), || true).unwrap();
    assert!(original.revoke().is_err());
    assert!(reissued.current());
    RememberedAccess::clear(dir.path()).unwrap();
    assert!(!reissued.check());
    let installed = fixture(open(), |_, _| panic!("new installation has no consent"));
    assert!(installed.target("saved-1", &peer()).unwrap().restore(id()).is_none());
}

#[test]
fn review_and_the_host_tool_distinguish_aliases_and_changed_keys_for_one_account() {
    let dir = crate::test_dir::new("ssh-display");
    let access = RememberedAccess::open(dir.path(), "main", "rex", "olo");
    let app = approving(access.clone());
    let peer = Verified { hostname: "2001:db8::15".into(), ..peer() };
    let host = "host-0123456789abcdef0123456789abcdef";
    let account = "alice@[2001:db8::15]:2222";
    let show = |permit: &Permit| {
        let target = &permit.route.target;
        let mut grants = access.list();
        grants.reverse();
        let index = grants.iter().position(|(key, _)| key == &target.key).unwrap();
        let caption = target.display_account();
        assert_eq!(review_accounts(&grants)[index].as_ref(), Some(&caption));
        assert_eq!(permit.account(), account);
        caption
    };
    let original = app.target(host, &peer).unwrap().authorize(id(), || true).unwrap();
    assert_eq!(show(&original), account);
    let key = &original.route.target.key;
    let malformed = "alice@[2001:db8::15]:2222 (local)";
    let mixed = [(key.clone(), malformed.into()), ("other".into(), original.route.target.label.clone())];
    assert_eq!(review_accounts(&mixed), [None, None]);

    let alias = app.target("alias", &peer).unwrap().authorize(id(), || true).unwrap();
    let new_key = Verified { key: "ssh-ed25519 replacement".into(), ..peer };
    let rotated = app.target(host, &new_key).unwrap().authorize(id(), || true).unwrap();
    let names = [show(&original), show(&alias), show(&rotated)];
    assert_eq!(names.iter().collect::<std::collections::BTreeSet<_>>().len(), 3);
    for name in &names {
        let (shown, reference) = name.split_once(" · ").unwrap();
        assert_eq!(shown, account);
        let code = reference.split('-').next().unwrap();
        assert!(code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    alias.revoke().unwrap();
    assert_ne!(show(&rotated), show(&original));
    original.revoke().unwrap();
    assert!(rotated.current());
    assert_eq!(show(&rotated), account);
}

#[test]
fn a_connection_grant_relays_only_its_own_agent_requests_and_drops_late_replies() {
    let dir = crate::test_dir::new("ssh-once");
    let access = RememberedAccess::open(dir.path(), "main", "rex", "olo");
    let live = Arc::new(AtomicBool::new(true));
    let parent = live.clone();
    let token = id();
    let app = fixture(access.clone().while_current(move || parent.load(Ordering::Acquire)), move |query, _| match query {
        Query::Authorize { connection, .. } if connection == token => grant(false),
        Query::Check { ticket } if !ticket.remember && ticket.connection == token => Some(Response::AppSsh { reply: Reply::Valid }),
        Query::Keys { ticket } if ticket.connection == token => Some(Response::SshKeys { keys: Vec::new() }),
        Query::Sign { ticket, key, data, flags } if !ticket.remember && ticket.connection == token && key == "aw==" && data == "ZA==" => match flags {
            0 => Some(Response::SshKeys { keys: Vec::new() }),
            2 => Some(Response::SshSignature { signature: "cw==".into() }),
            4 => {
                live.store(false, Ordering::Release);
                Some(Response::SshSignature { signature: "cw==".into() })
            }
            _ => panic!("unsupported signature flags"),
        },
        _ => panic!("unexpected request"),
    });
    let permit = app.target("saved", &peer()).unwrap().authorize(token, || true).unwrap();
    assert!(!permit.remembered() && access.list().is_empty());
    assert!(app.target("saved", &peer()).unwrap().restore(id()).is_none());
    let origin = SshOrigin { host: "saved".into(), address: permit.account(), terminal: None, key: None };
    let sign = |flags| Request::SshSignFor { origin: origin.clone(), key: "aw==".into(), data: "ZA==".into(), flags };
    for request in [
        Request::SshKeys,
        Request::Logins { url: "https://example.test".into() },
        Request::SshKeysFor { origin: SshOrigin { host: "other".into(), ..origin.clone() } },
        Request::SshKeysFor { origin: SshOrigin { address: "bob@build.example:2222".into(), ..origin.clone() } },
        Request::SshKeysFor { origin: SshOrigin { terminal: Some("pane".into()), ..origin.clone() } },
        sign(8),
        sign(0),
    ] {
        assert!(permit.relay(&request).is_none());
    }
    assert!(matches!(permit.relay(&Request::SshKeysFor { origin: origin.clone() }), Some(Response::SshKeys { .. })));
    assert!(matches!(permit.relay(&sign(2)), Some(Response::SshSignature { .. })));
    assert!(permit.relay(&sign(4)).is_none());
    assert!(!permit.current() && !permit.check());
}

#[test]
fn losing_a_connection_closes_the_question_and_a_late_yes_cannot_grant_access() {
    let dir = crate::test_dir::new("ssh-cancel");
    for early in [false, true] {
        let access = RememberedAccess::open(dir.path(), "main", "rex", "olo");
        let token = id();
        let app = fixture(access.clone(), move |query, keep| {
            assert!(matches!(query, Query::Authorize { .. }));
            let (ours, mut service) = UnixStream::pair().unwrap();
            service.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            if early {
                cancel(token);
            }
            keep(ours.try_clone().unwrap());
            if !early {
                cancel(token);
            }
            assert_eq!(service.read(&mut [0]).unwrap(), 0);
            grant(true)
        });
        assert!(app.target("saved", &peer()).unwrap().authorize(token, || true).is_err());
        assert!(access.list().is_empty());
    }
}

#[test]
fn a_connection_lost_during_the_save_cannot_leave_a_reusable_receipt() {
    let dir = crate::test_dir::new("ssh-stop");
    let access = RememberedAccess::open(dir.path(), "main", "rex", "olo");
    let connected = Arc::new(AtomicBool::new(true));
    let signal = connected.clone();
    access.on_change(move || signal.store(false, Ordering::Release));
    let app = approving(access.clone());
    let target = app.target("saved", &peer()).unwrap();
    let key = target.key.clone();
    let result = target.authorize(id(), || connected.load(Ordering::Acquire));
    assert!(result.is_err() && !connected.load(Ordering::Acquire));
    assert!(access.list().is_empty() && access.receipt(&key).is_none());
    assert!(app.target("saved", &peer()).unwrap().restore(id()).is_none());
}
